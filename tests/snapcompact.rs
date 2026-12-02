//! Snapcompact compaction-mode unit tests (bd-cv653.7.6).
//!
//! Pure logic: rasterizer determinism, PNG structure, details round-trip,
//! frame attachment/stripping, budget accounting, and mode parsing.
//! No mocks, fixtures, network, or providers (suite: unit).

#![allow(clippy::similar_names)]

use pi::compaction::{
    CompactionPreparation, CompactionPrivacy, CompactionRenderMode, FileOperations,
    ResolvedCompactionSettings, compact_local,
};
use pi::compaction_snap::{
    COMPACTION_SUMMARY_PREFIX, COMPACTION_SUMMARY_SUFFIX, SnapFrame, SnapPayload, attach_frames,
    frames_from_details, png_encode, render_frames, strip_snapcompact_images,
};
use pi::model::{ContentBlock, ImageContent, Message, TextContent, UserContent, UserMessage};
use sha2::{Digest, Sha256};
use std::fmt::Write as _;

const FRAME_WIDTH: u32 = 960;

fn sample_transcript() -> String {
    let mut lines = vec![
        "[User]: Fix the login bug in src/auth.rs".to_string(),
        "[Assistant]: I'll start by reading the auth module.".to_string(),
        "[Tool Call]: read(src/auth.rs)".to_string(),
        "[Tool Result]: fn login(user: &str) -> Result<Token, AuthError>".to_string(),
        "[Assistant]: Found the issue: expired tokens are cached.".to_string(),
        "[User]: Please add a regression test.".to_string(),
    ];
    // Pad past one frame so multi-frame splitting is exercised.
    for i in 0..200 {
        lines.push(format!(
            "[Assistant]: progress line {i} with some detail text"
        ));
    }
    lines.join("\n")
}

fn summary_body_text() -> String {
    format!("{COMPACTION_SUMMARY_PREFIX}body{COMPACTION_SUMMARY_SUFFIX}")
}

fn preparation(source: &str) -> CompactionPreparation {
    CompactionPreparation {
        first_kept_entry_id: "recent-turn".to_string(),
        messages_to_summarize: vec![pi::session::SessionMessage::User {
            content: UserContent::Text(source.to_string()),
            timestamp: Some(1),
        }],
        turn_prefix_messages: Vec::new(),
        is_split_turn: false,
        tokens_before: 12_000,
        retained_tokens: None,
        previous_summary: None,
        file_ops: FileOperations::default(),
        settings: ResolvedCompactionSettings {
            render_mode: CompactionRenderMode::SnapCompact,
            ..ResolvedCompactionSettings::default()
        },
    }
}

#[test]
fn native_compaction_persists_the_complete_screened_source_used_for_images() {
    let secret = "CUSTOM-ARCHIVE-SECRET-8432";
    let source = format!("retain caf\u{e9}\r\n\t\u{65e5}\u{672c}, never disclose {secret}");
    let privacy = CompactionPrivacy::from_settings(Some(&pi::secrets::SecretsSettings {
        mode: Some("obfuscate".to_string()),
        extra_patterns: Some(vec![secret.to_string()]),
    }));
    let mut prep = preparation(&source);
    prep.is_split_turn = true;
    prep.turn_prefix_messages = vec![pi::session::SessionMessage::User {
        content: UserContent::Text("SPLIT-TURN-FACT".to_string()),
        timestamp: Some(2),
    }];
    let result = compact_local(prep, &privacy);
    let payload = result.snap_payload.expect("screened archive retained");
    let kept = payload.source_text.as_deref().expect("source retained");
    assert!(kept.contains("caf\u{e9}\r\n\t\u{65e5}\u{672c}"));
    assert!(!kept.contains(secret));
    assert!(kept.contains("<pi-secret:"));
    assert!(kept.contains("SPLIT-TURN-FACT"));
    assert_eq!(payload.frames, render_frames(kept));
    let details = pi::compaction_snap::payload_to_details(None, &payload);
    assert_eq!(frames_from_details(Some(&details)), Some(payload));

    let blocked = CompactionPrivacy::from_settings(Some(&pi::secrets::SecretsSettings {
        mode: Some("block".to_string()),
        extra_patterns: Some(vec![secret.to_string()]),
    }));
    let refused = compact_local(preparation(&source), &blocked);
    assert!(refused.snap_payload.is_none());
    assert!(!refused.summary.contains(secret));
}

#[test]
fn source_only_archives_remain_readable_on_both_model_types() {
    let source = "[User]: retained source survives visual-budget refusal caf\u{e9}.";
    let payload = SnapPayload::new(Vec::new()).with_source_text(source.to_string());
    let canonical = attach_frames(base_summary_message(), Some(&payload));
    assert!(matches!(canonical, Message::Custom(_)));
    for vision in [false, true] {
        let mut messages = vec![canonical.clone()];
        strip_snapcompact_images(&mut messages, vision);
        let wire = serde_json::to_string(&messages).unwrap();
        // A source-only session can reconstruct a vision reading on replay;
        // the source itself remains exact for the non-vision request.
        assert_eq!(wire.contains(source), !vision);
        assert_eq!(wire.contains("image/png"), vision);
    }
}

#[test]
fn source_reading_survives_corrupt_frames_but_never_invalid_source_metadata() {
    let source = "[User]: durable ARCHIVED-FACT";
    let mut details = serde_json::json!({
        "snapcompact": {
            "schema": pi::compaction_snap::SNAPCOMPACT_DETAILS_SCHEMA,
            "sourceText": source,
            "frames": [{"png":"corrupt", "width":960, "height":64}],
        }
    });
    let payload = frames_from_details(Some(&details)).expect("valid source survives");
    assert!(payload.frames.is_empty());
    assert_eq!(payload.source_text.as_deref(), Some(source));
    let canonical = attach_frames(base_summary_message(), Some(&payload));
    let mut messages = vec![canonical];
    strip_snapcompact_images(&mut messages, false);
    assert!(
        serde_json::to_string(&messages)
            .unwrap()
            .contains("ARCHIVED-FACT")
    );

    for invalid in [
        serde_json::Value::Null,
        serde_json::json!(false),
        serde_json::json!("x".repeat(pi::compaction_snap::MAX_SOURCE_TEXT_BYTES + 1)),
    ] {
        details["snapcompact"]["sourceText"] = invalid;
        assert!(frames_from_details(Some(&details)).is_none());
    }
    details["snapcompact"]["sourceText"] = serde_json::json!(source);
    details["snapcompact"]["schema"] = serde_json::json!("unknown.v2");
    assert!(frames_from_details(Some(&details)).is_none());
}

#[test]
fn unsupported_source_attachment_shape_cannot_drop_source_and_append_untrusted_frames() {
    let message = Message::User(UserMessage {
        content: UserContent::Blocks(vec![
            ContentBlock::Text(TextContent::new(summary_body_text())),
            ContentBlock::Text(TextContent::new("second text block")),
        ]),
        timestamp: 7,
    });
    let original = serde_json::to_value(&message).unwrap();
    let payload = SnapPayload::new(render_frames("unrelated image text"))
        .with_source_text("screened source".to_string());
    let attached = attach_frames(message, Some(&payload));
    assert_eq!(serde_json::to_value(attached).unwrap(), original);
}

#[test]
fn rendering_is_deterministic_byte_for_byte() {
    let t = sample_transcript();
    let a = render_frames(&t);
    let b = render_frames(&t);
    assert_eq!(a.len(), b.len());
    assert!(!a.is_empty());
    for (fa, fb) in a.iter().zip(b.iter()) {
        assert_eq!(
            fa.png, fb.png,
            "identical transcripts must yield identical PNG bytes"
        );
        assert_eq!(fa.width, FRAME_WIDTH);
        assert_eq!(fa.width, fb.width);
        assert_eq!(fa.height, fb.height);
    }
}

// Golden hash pins the exact renderer output (font table + palette +
// geometry + flate2 output). Any intentional visual change requires updating
// this constant in the same commit, with a reviewer-visible diff of the
// rendered output. Last change: 0e3c34114 enabled `flate2`'s `zlib-rs`
// backend in Cargo.toml (`src/compaction_snap.rs` and the 960x64 raster are
// unchanged; only the deflate bitstream differs from `miniz_oxide`).
const GOLDEN_SHA256: &str = "93b87c0e8637c675f1b298f2a844101cd1a187275f4b96911899b012c5b0fa09";

#[test]
fn golden_hash_matches_committed_renderer_output() {
    let small = render_frames("[User]: golden\n");
    assert_eq!(small.len(), 1);
    assert_eq!((small[0].width, small[0].height), (FRAME_WIDTH, 64));
    let mut h = Sha256::new();
    h.update(small[0].png.as_bytes());
    let digest: String = h
        .finalize()
        .iter()
        .fold(String::with_capacity(64), |mut s, b| {
            let _ = write!(s, "{b:02x}");
            s
        });
    assert_eq!(
        digest, GOLDEN_SHA256,
        "renderer output drifted from committed golden"
    );
}

#[test]
fn long_transcripts_split_into_bounded_frames() {
    let frames = render_frames(&sample_transcript());
    assert!(frames.len() >= 2, "200+ lines must span multiple frames");
    for frame in &frames {
        assert!(frame.height <= 1280);
    }
}

#[test]
fn non_ascii_and_tabs_render_deterministically_as_placeholders() {
    // Tab expands to four spaces; non-ASCII collapses to '?'.
    let a = render_frames("[User]: héllo\tworld 日本");
    let b = render_frames("[User]: h?llo    world ??");
    assert_eq!(a, b, "non-printables normalize consistently");
}

/// Reference bitwise IEEE CRC-32 mirroring the implementation contract.
mod reference_crc {
    pub fn crc32_ieee(data: &[u8]) -> u32 {
        let mut crc: u32 = 0xFFFF_FFFF;
        for &b in data {
            crc ^= u32::from(b);
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
            }
        }
        !crc
    }
}

#[test]
fn png_output_is_structurally_valid() {
    let rgb = vec![128u8; 8 * 6 * 3];
    let png = png_encode(8, 6, &rgb);
    assert_eq!(&png[..8], &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);

    let mut off = 8;
    let mut saw_idat = false;
    while off < png.len() {
        let len = u32::from_be_bytes([png[off], png[off + 1], png[off + 2], png[off + 3]]) as usize;
        let kind = &png[off + 4..off + 8];
        let data_start = off + 8;
        let crc_at = data_start + len;
        let expected_crc = u32::from_be_bytes([
            png[crc_at],
            png[crc_at + 1],
            png[crc_at + 2],
            png[crc_at + 3],
        ]);
        assert_eq!(
            reference_crc::crc32_ieee(&png[off + 4..crc_at]),
            expected_crc,
            "chunk {kind:?} CRC mismatch"
        );
        match kind {
            b"IHDR" => assert_eq!(len, 13),
            b"IDAT" => saw_idat = true,
            b"IEND" => assert_eq!(len, 0),
            _ => {}
        }
        off = crc_at + 4;
    }
    assert!(saw_idat, "missing IDAT chunk");
}

#[test]
fn details_round_trip_preserves_payload_and_other_keys() {
    let frames = render_frames("[User]: hello\n");
    let payload = SnapPayload::new(frames);
    let existing = serde_json::json!({
        "readFiles": ["src/auth.rs"],
        "modifiedFiles": [],
    });
    let merged = pi::compaction_snap::payload_to_details(Some(existing), &payload);

    // Unrelated detail keys survive the merge alongside the snapcompact key.
    let files = merged
        .get("readFiles")
        .and_then(|v| v.as_array())
        .expect("readFiles array survives merge");
    assert_eq!(files[0], "src/auth.rs");

    let extracted = frames_from_details(Some(&merged)).expect("schema-valid payload extracts");
    assert_eq!(
        extracted.schema,
        pi::compaction_snap::SNAPCOMPACT_DETAILS_SCHEMA
    );
    assert_eq!(extracted.frames.len(), payload.frames.len());

    // Corrupt schema fails closed.
    let mut bad = merged.clone();
    bad["snapcompact"]["schema"] = serde_json::Value::String("alien.v99".into());
    assert!(frames_from_details(Some(&bad)).is_none());
    // Missing key fails closed.
    assert!(frames_from_details(Some(&serde_json::json!({}))).is_none());
}

fn base_summary_message() -> Message {
    Message::User(UserMessage {
        content: UserContent::Text(summary_body_text()),
        timestamp: 7,
    })
}

/// A frame from the production renderer. Attachment validates each frame's
/// PNG integrity and geometry, so placeholder bytes are rejected.
fn rendered_frame(text: &str) -> SnapFrame {
    render_frames(text).remove(0)
}

#[test]
fn attach_frames_places_images_after_text_block() {
    let first = rendered_frame("[User]: first frame");
    let expected = first.png.clone();
    let payload = SnapPayload::new(vec![first, rendered_frame("[User]: second frame")]);
    let attached = attach_frames(base_summary_message(), Some(&payload));

    let Message::User(user) = attached else {
        panic!("user message expected");
    };
    let UserContent::Blocks(blocks) = &user.content else {
        panic!("blocks expected after attachment");
    };
    assert_eq!(blocks.len(), 3);
    assert!(matches!(&blocks[0], ContentBlock::Text(t) if t.text.contains("<summary>")));
    assert!(
        matches!(&blocks[1], ContentBlock::Image(ImageContent { data, mime_type })
        if *data == expected && mime_type == "image/png")
    );
    assert_eq!(user.timestamp, 7, "timestamp preserved from source entry");

    // No payload → untouched text message (structural; Message lacks PartialEq).
    match attach_frames(base_summary_message(), None) {
        Message::User(u) => match u.content {
            UserContent::Text(t) => assert_eq!(t, summary_body_text()),
            other @ UserContent::Blocks(_) => panic!("expected plain text content, got {other:?}"),
        },
        _ => panic!("expected user message"),
    }
}

#[test]
fn strip_removes_only_compaction_summary_images() {
    let summary = Message::User(UserMessage {
        content: UserContent::Blocks(vec![
            ContentBlock::Text(TextContent::new(summary_body_text())),
            ContentBlock::Image(ImageContent {
                data: "QQ==".into(),
                mime_type: "image/png".into(),
            }),
            ContentBlock::Image(ImageContent {
                data: "Qg==".into(),
                mime_type: "image/png".into(),
            }),
        ]),
        timestamp: 1,
    });
    let user_photo = Message::User(UserMessage {
        content: UserContent::Blocks(vec![ContentBlock::Image(ImageContent {
            data: "Qw==".into(),
            mime_type: "image/png".into(),
        })]),
        timestamp: 2,
    });
    let assistant = Message::User(UserMessage {
        content: UserContent::Text("plain".to_string()),
        timestamp: 3,
    });
    let mut msgs = vec![summary, user_photo, assistant];

    let stats = strip_snapcompact_images(&mut msgs, false);
    assert_eq!(stats.removed_frames, 2);
    assert_eq!(stats.affected_messages, 1);

    let UserContent::Blocks(left) = user_blocks(&msgs[0]) else {
        panic!("blocks expected");
    };
    assert_eq!(left.len(), 1, "frames stripped, text kept");
    let UserContent::Blocks(photo) = user_blocks(&msgs[1]) else {
        panic!("blocks expected");
    };
    assert_eq!(photo.len(), 1, "user-pasted images are never touched");

    assert_eq!(
        strip_snapcompact_images(&mut msgs, true),
        pi::compaction_snap::StripStats::default()
    );
}

fn user_blocks(m: &Message) -> &UserContent {
    match m {
        Message::User(u) => &u.content,
        _ => panic!("user message expected"),
    }
}

#[test]
fn budget_accounting_counts_attached_frame_tokens() {
    use pi::compaction::estimate_entries_context_tokens;
    use pi::session::{EntryBase, MessageEntry, SessionEntry, SessionMessage};

    fn base(id: &str) -> EntryBase {
        EntryBase {
            id: Some(id.to_string()),
            parent_id: None,
            timestamp: "0".to_string(),
        }
    }

    let text_only = SessionEntry::Message(MessageEntry {
        base: base("m1"),
        message: SessionMessage::User {
            content: UserContent::Text("hi".to_string()),
            timestamp: Some(0),
        },
    });
    let with_image = SessionEntry::Message(MessageEntry {
        base: base("m2"),
        message: SessionMessage::User {
            content: UserContent::Blocks(vec![
                ContentBlock::Text(TextContent::new("hi")),
                ContentBlock::Image(ImageContent {
                    data: "QQ==".to_string(),
                    mime_type: "image/png".to_string(),
                }),
            ]),
            timestamp: Some(0),
        },
    });

    // Images are billed at IMAGE_TOKEN_ESTIMATE (1200 tokens) flat; the
    // Blocks form adds one trailing-newline char to the text bucket
    // ("hi\n" → 3 chars ÷ 3 = 1 token vs "hi" → 0), hence 1201 total.
    let delta = estimate_entries_context_tokens(&[&with_image])
        - estimate_entries_context_tokens(&[&text_only]);
    assert_eq!(
        delta, 1201,
        "each attached snapcompact frame must be billed at the documented flat image estimate"
    );
}

#[test]
fn render_mode_parses_config_values() {
    let mode: CompactionRenderMode = "snapcompact".parse().expect("parse snapcompact");
    assert_eq!(mode, CompactionRenderMode::SnapCompact);
    let mode: CompactionRenderMode = "text".parse().expect("parse text");
    assert_eq!(mode, CompactionRenderMode::Text);
    assert!("bogus".parse::<CompactionRenderMode>().is_err());
    assert_eq!(CompactionRenderMode::default(), CompactionRenderMode::Text);
}
