//! Incremental compression resources for the extension realm.
//!
//! Every call consumes and produces at most 64 KiB. The codec retains its
//! native window, never the entire input or output. Opaque callback handles
//! release their codec on close, failure, garbage collection, or realm
//! retirement; the runtime holds only weak references for quota and teardown.

use super::{PIJS_ZLIB_MAX_INPUT_BYTES, PIJS_ZLIB_MAX_OUTPUT_BYTES, current_extension_id};
use flate2::{Compress, Compression, Decompress, FlushCompress, FlushDecompress, Status};
use rquickjs::function::Func;
use rquickjs::{Ctx, Exception, IntoJs, Object, TypedArray, Value};
use std::cell::RefCell;
use std::rc::{Rc, Weak};

const MAX_CHUNK_BYTES: usize = 64 * 1024;
const MAX_CODECS: usize = 32;

#[derive(Debug)]
struct Failure {
    code: &'static str,
    message: String,
}

impl Failure {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    fn throw(self, ctx: &Ctx<'_>) -> rquickjs::Error {
        match Exception::from_message(ctx.clone(), &self.message) {
            Ok(exception) => match exception.as_object().set("code", self.code) {
                Ok(()) => exception.throw(),
                Err(error) => error,
            },
            Err(error) => error,
        }
    }
}

type Result<T> = std::result::Result<T, Failure>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Format {
    Gzip,
    Deflate,
    Raw,
}

impl Format {
    fn parse(format: &str) -> Result<Self> {
        match format {
            "gzip" => Ok(Self::Gzip),
            "deflate" => Ok(Self::Deflate),
            "deflate-raw" => Ok(Self::Raw),
            _ => Err(Failure::new(
                "ERR_INVALID_ARG_VALUE",
                "Unsupported compression format",
            )),
        }
    }

    fn decoder(self) -> Decompress {
        match self {
            Self::Gzip => Decompress::new_gzip(15),
            Self::Deflate => Decompress::new(true),
            Self::Raw => Decompress::new(false),
        }
    }
}

enum Engine {
    Encoder(Compress),
    Decoder(Decompress),
}

struct Codec {
    engine: Engine,
    format: Format,
    concatenate: bool,
    ended: bool,
    input_bytes: usize,
    output_bytes: usize,
    chunk_size: usize,
}

impl Codec {
    fn new(
        format: Format,
        decode: bool,
        concatenate: bool,
        level: i32,
        chunk_size: usize,
    ) -> Result<Self> {
        if !(-1..=9).contains(&level) || !(64..=MAX_CHUNK_BYTES).contains(&chunk_size) {
            return Err(Failure::new(
                "ERR_OUT_OF_RANGE",
                "Invalid compression level or chunkSize",
            ));
        }
        if concatenate && (!decode || format != Format::Gzip) {
            return Err(Failure::new(
                "ERR_INVALID_ARG_VALUE",
                "Only gzip decoding accepts concatenated members",
            ));
        }
        let engine = if decode {
            Engine::Decoder(format.decoder())
        } else {
            let level =
                u32::try_from(level).map_or_else(|_| Compression::default(), Compression::new);
            Engine::Encoder(match format {
                Format::Gzip => Compress::new_gzip(level, 15),
                Format::Deflate => Compress::new(level, true),
                Format::Raw => Compress::new(level, false),
            })
        };
        Ok(Self {
            engine,
            format,
            concatenate,
            ended: false,
            input_bytes: 0,
            output_bytes: 0,
            chunk_size,
        })
    }

    fn step(&mut self, input: &[u8], flush: u8) -> Result<Step> {
        if !matches!(flush, 0 | 2 | 3 | 4) {
            return Err(Failure::new(
                "ERR_INVALID_ARG_VALUE",
                "Unsupported compression flush mode",
            ));
        }
        if input.len() > MAX_CHUNK_BYTES
            || input.len() > PIJS_ZLIB_MAX_INPUT_BYTES.saturating_sub(self.input_bytes)
        {
            return Err(Failure::new(
                "ERR_PI_COMPRESSION_LIMIT",
                "Compression input exceeds its chunk or 16 MiB stream limit",
            ));
        }
        if self.ended {
            if input.is_empty() {
                return Ok(Step {
                    consumed: 0,
                    output: Vec::new(),
                    pending: false,
                    finished: true,
                });
            }
            if !self.concatenate {
                return Err(Failure::new(
                    "Z_DATA_ERROR",
                    "Unexpected bytes after the compressed stream",
                ));
            }
            self.engine = Engine::Decoder(self.format.decoder());
            self.ended = false;
        }

        // One extra byte detects a decompression bomb at the exact cumulative
        // limit without allocating its remaining expanded output.
        let capacity = self
            .chunk_size
            .min(PIJS_ZLIB_MAX_OUTPUT_BYTES.saturating_sub(self.output_bytes) + 1);
        let mut output = vec![0; capacity];
        let (status, consumed, produced) = match &mut self.engine {
            Engine::Encoder(encoder) => {
                let before_in = encoder.total_in();
                let before_out = encoder.total_out();
                let mode = match flush {
                    2 => FlushCompress::Sync,
                    3 => FlushCompress::Full,
                    4 => FlushCompress::Finish,
                    _ => FlushCompress::None,
                };
                let status = encoder
                    .compress(input, &mut output, mode)
                    .map_err(|error| {
                        Failure::new("Z_STREAM_ERROR", format!("Compression failed: {error}"))
                    })?;
                (
                    status,
                    encoder.total_in() - before_in,
                    encoder.total_out() - before_out,
                )
            }
            Engine::Decoder(decoder) => {
                let before_in = decoder.total_in();
                let before_out = decoder.total_out();
                // Finish promises an output buffer large enough for all
                // remaining output. Bounded incremental inflation instead
                // drains with None and checks StreamEnd when input ends.
                let status = decoder
                    .decompress(input, &mut output, FlushDecompress::None)
                    .map_err(|error| {
                        Failure::new("Z_DATA_ERROR", format!("Decompression failed: {error}"))
                    })?;
                (
                    status,
                    decoder.total_in() - before_in,
                    decoder.total_out() - before_out,
                )
            }
        };
        let consumed = usize::try_from(consumed)
            .map_err(|_| Failure::new("Z_STREAM_ERROR", "Invalid compression input count"))?;
        let produced = usize::try_from(produced)
            .map_err(|_| Failure::new("Z_STREAM_ERROR", "Invalid compression output count"))?;
        self.input_bytes += consumed;
        self.output_bytes += produced;
        if self.output_bytes > PIJS_ZLIB_MAX_OUTPUT_BYTES {
            return Err(Failure::new(
                "ERR_PI_COMPRESSION_LIMIT",
                "Compression output exceeds the 64 MiB stream limit",
            ));
        }
        output.truncate(produced);
        self.ended = status == Status::StreamEnd;
        if self.ended && consumed < input.len() && !self.concatenate {
            return Err(Failure::new(
                "Z_DATA_ERROR",
                "Unexpected bytes after the compressed stream",
            ));
        }
        if !self.ended && consumed == 0 && produced == 0 && (flush == 4 || !input.is_empty()) {
            return Err(Failure::new(
                "Z_BUF_ERROR",
                "Compressed stream ended before its final block or checksum",
            ));
        }
        Ok(Step {
            consumed,
            pending: consumed < input.len()
                || (!self.ended && (produced == capacity || flush == 4)),
            output,
            finished: self.ended,
        })
    }
}

struct Step {
    consumed: usize,
    output: Vec<u8>,
    pending: bool,
    finished: bool,
}

impl<'js> IntoJs<'js> for Step {
    fn into_js(self, ctx: &Ctx<'js>) -> rquickjs::Result<Value<'js>> {
        let object = Object::new(ctx.clone())?;
        object.set("consumed", self.consumed)?;
        object.set("output", TypedArray::new(ctx.clone(), self.output)?)?;
        object.set("pending", self.pending)?;
        object.set("finished", self.finished)?;
        Ok(object.into_value())
    }
}

struct Resource {
    owner: Option<String>,
    codec: Option<Codec>,
}

impl Resource {
    fn authorize(&self, owner: Option<&str>) -> Result<()> {
        if self.owner.as_deref() == owner {
            Ok(())
        } else {
            Err(Failure::new(
                "ERR_PI_COMPRESSION_OWNER",
                "Compression resource belongs to another extension",
            ))
        }
    }
}

struct Handle(Rc<RefCell<Resource>>);

impl<'js> IntoJs<'js> for Handle {
    fn into_js(self, ctx: &Ctx<'js>) -> rquickjs::Result<Value<'js>> {
        let object = Object::new(ctx.clone())?;
        let state = Rc::clone(&self.0);
        object.set(
            "step",
            Func::from(
                move |ctx: Ctx<'_>,
                      input: TypedArray<'_, u8>,
                      flush: u8|
                      -> rquickjs::Result<Step> {
                    let owner = current_extension_id(&ctx);
                    let result = {
                        let mut resource = state.borrow_mut();
                        resource.authorize(owner.as_deref()).and_then(|()| {
                            let result = input
                                .as_bytes()
                                .ok_or_else(|| {
                                    Failure::new(
                                        "ERR_INVALID_ARG_TYPE",
                                        "Detached compression input",
                                    )
                                })
                                .and_then(|input| {
                                    resource
                                        .codec
                                        .as_mut()
                                        .ok_or_else(|| {
                                            Failure::new(
                                                "ERR_STREAM_DESTROYED",
                                                "Compression resource is closed",
                                            )
                                        })?
                                        .step(input, flush)
                                });
                            if result.is_err() {
                                resource.codec = None;
                            }
                            result
                        })
                    };
                    result.map_err(|error| error.throw(&ctx))
                },
            ),
        )?;
        object.set(
            "close",
            Func::from(move |ctx: Ctx<'_>| -> rquickjs::Result<()> {
                let owner = current_extension_id(&ctx);
                let result = {
                    let mut resource = self.0.borrow_mut();
                    resource.authorize(owner.as_deref()).map(|()| {
                        resource.codec = None;
                    })
                };
                result.map_err(|error| error.throw(&ctx))
            }),
        )?;
        Ok(object.into_value())
    }
}

#[derive(Default)]
pub(super) struct CompressionRuntime {
    resources: Vec<Weak<RefCell<Resource>>>,
    retired: bool,
}

impl CompressionRuntime {
    fn open(&mut self, codec: Codec, owner: Option<String>) -> Result<Handle> {
        if self.retired {
            return Err(Failure::new(
                "ERR_STREAM_DESTROYED",
                "Compression runtime is retired",
            ));
        }
        self.resources.retain(|resource| {
            resource
                .upgrade()
                .is_some_and(|resource| resource.borrow().codec.is_some())
        });
        if self.resources.len() >= MAX_CODECS {
            return Err(Failure::new(
                "ERR_PI_COMPRESSION_LIMIT",
                "At most 32 compression streams may be active",
            ));
        }
        let resource = Rc::new(RefCell::new(Resource {
            owner,
            codec: Some(codec),
        }));
        self.resources.push(Rc::downgrade(&resource));
        Ok(Handle(resource))
    }

    pub(super) fn retire(&mut self) {
        self.retired = true;
        for resource in self
            .resources
            .drain(..)
            .filter_map(|resource| resource.upgrade())
        {
            resource.borrow_mut().codec = None;
        }
    }

    #[cfg(test)]
    pub(super) fn active_count(&self) -> usize {
        self.resources
            .iter()
            .filter_map(Weak::upgrade)
            .filter(|resource| resource.borrow().codec.is_some())
            .count()
    }
}

pub(super) fn install(
    ctx: &Ctx<'_>,
    runtime: Rc<RefCell<CompressionRuntime>>,
) -> rquickjs::Result<()> {
    ctx.globals().set(
        "__pi_compression_create_native",
        Func::from(
            move |ctx: Ctx<'_>,
                  format: String,
                  decode: bool,
                  concatenate: bool,
                  level: i32,
                  chunk_size: usize|
                  -> rquickjs::Result<Handle> {
                let owner = current_extension_id(&ctx);
                let result = Format::parse(&format)
                    .and_then(|format| Codec::new(format, decode, concatenate, level, chunk_size))
                    .and_then(|codec| runtime.borrow_mut().open(codec, owner));
                result.map_err(|error| error.throw(&ctx))
            },
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    fn run(codec: &mut Codec, input: &[u8], flush: u8) -> Result<Vec<u8>> {
        let mut output = Vec::new();
        let mut offset = 0;
        loop {
            let end = input.len().min(offset + MAX_CHUNK_BYTES);
            let result = codec.step(
                &input[offset..end],
                if end == input.len() { flush } else { 0 },
            )?;
            offset += result.consumed;
            assert!(result.output.len() <= codec.chunk_size);
            output.extend(result.output);
            if offset == input.len() && !result.pending {
                return Ok(output);
            }
        }
    }

    #[test]
    fn native_codecs_emit_incrementally_and_interoperate_with_reader_decoders() {
        let input: Vec<u8> = (0..256 * 1024)
            .map(|index| u8::try_from(index % 251).unwrap())
            .collect();
        for format in [Format::Gzip, Format::Deflate, Format::Raw] {
            let mut encoder = Codec::new(format, false, false, 0, 1024).unwrap();
            let mut encoded = run(&mut encoder, &input, 0).unwrap();
            assert!(
                encoded.len() > input.len() / 2,
                "output must precede finalization"
            );
            let mut decoder = Codec::new(format, true, false, -1, 1024).unwrap();
            let mut decoded = run(&mut decoder, &encoded, 0).unwrap();
            assert!(
                !decoded.is_empty(),
                "partial encoded bytes must already decode"
            );
            let tail = run(&mut encoder, &[], 4).unwrap();
            decoded.extend(run(&mut decoder, &tail, 4).unwrap());
            encoded.extend(tail);
            assert_eq!(decoded, input);
            let mut independent: Box<dyn Read + '_> = match format {
                Format::Gzip => Box::new(flate2::read::GzDecoder::new(encoded.as_slice())),
                Format::Deflate => Box::new(flate2::read::ZlibDecoder::new(encoded.as_slice())),
                Format::Raw => Box::new(flate2::read::DeflateDecoder::new(encoded.as_slice())),
            };
            let mut read = Vec::new();
            independent.read_to_end(&mut read).unwrap();
            assert_eq!(read, input);
        }
    }

    #[test]
    fn strict_decoders_reject_truncation_checksums_and_extra_members() {
        let mut encoder = Codec::new(Format::Gzip, false, false, -1, 1024).unwrap();
        let encoded = run(&mut encoder, b"native checksum", 4).unwrap();
        for malformed in [
            encoded[..encoded.len() - 1].to_vec(),
            {
                let mut corrupt = encoded.clone();
                let index = corrupt.len() - 8;
                corrupt[index] ^= 1;
                corrupt
            },
            [encoded.as_slice(), encoded.as_slice()].concat(),
        ] {
            let mut decoder = Codec::new(Format::Gzip, true, false, -1, 1024).unwrap();
            assert!(run(&mut decoder, &malformed, 4).is_err());
        }
        let mut concatenated = Codec::new(Format::Gzip, true, true, -1, 1024).unwrap();
        assert_eq!(
            run(
                &mut concatenated,
                &[encoded.as_slice(), encoded.as_slice()].concat(),
                4
            )
            .unwrap(),
            b"native checksumnative checksum"
        );
        let mut split = Codec::new(Format::Gzip, true, true, -1, 1024).unwrap();
        assert_eq!(run(&mut split, &encoded, 0).unwrap(), b"native checksum");
        assert_eq!(run(&mut split, &encoded, 4).unwrap(), b"native checksum");
    }

    #[test]
    fn decompression_limit_rejects_expansion_without_collecting_the_whole_output() {
        let block = vec![0; MAX_CHUNK_BYTES].into_boxed_slice();
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), Compression::fast());
        for _ in 0..=(PIJS_ZLIB_MAX_OUTPUT_BYTES / block.len()) {
            encoder.write_all(&block).unwrap();
        }
        let encoded = encoder.finish().unwrap();
        let mut decoder = Codec::new(Format::Gzip, true, false, -1, MAX_CHUNK_BYTES).unwrap();
        let mut offset = 0;
        loop {
            let end = encoded.len().min(offset + MAX_CHUNK_BYTES);
            match decoder.step(
                &encoded[offset..end],
                if end == encoded.len() { 4 } else { 0 },
            ) {
                Ok(step) => {
                    offset += step.consumed;
                    assert!(step.output.len() <= MAX_CHUNK_BYTES);
                }
                Err(error) => {
                    assert_eq!(error.code, "ERR_PI_COMPRESSION_LIMIT");
                    break;
                }
            }
        }
    }

    #[test]
    fn quotas_ownership_close_gc_and_retirement_keep_native_state_bounded() {
        let mut runtime = CompressionRuntime::default();
        let make = || Codec::new(Format::Gzip, false, false, -1, 1024).unwrap();
        let mut handles: Vec<_> = (0..MAX_CODECS)
            .map(|_| runtime.open(make(), Some("a".into())).unwrap())
            .collect();
        assert!(runtime.open(make(), Some("a".into())).is_err());
        assert!(handles[0].0.borrow().authorize(Some("b")).is_err());
        assert!(handles[0].0.borrow().codec.is_some());
        handles[0].0.borrow_mut().codec = None;
        handles.push(runtime.open(make(), Some("a".into())).unwrap());
        assert_eq!(runtime.active_count(), MAX_CODECS);
        drop(handles.pop());
        assert_eq!(runtime.active_count(), MAX_CODECS - 1);
        let last = runtime.open(make(), Some("a".into())).unwrap();
        runtime.retire();
        assert_eq!(runtime.active_count(), 0);
        assert!(last.0.borrow().codec.is_none());
        assert!(runtime.open(make(), None).is_err());
    }
}
