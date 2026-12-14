//! JWT decoding, Base64, cryptographic hashing, and UUID generation skills.

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD};
use rb_core::i18n::{self, LocaleTable};
use rb_core::media::{encode_hex_lower, truncate_chars};
use rb_core::time::format_shanghai_datetime;
use rb_core::{DomainError, Result};
use sha2::{Digest, Sha256, Sha512};

use super::time::format_rel_time;
use crate::skills::{SkillContext, SkillOutcome};

struct CodecText {
    jwt_syntax: &'static str,
    jwt_too_large: &'static str,
    jwt_bad_fmt: &'static str,
    jwt_bad_hdr: &'static str,
    jwt_bad_pay: &'static str,
    jwt_valid: &'static str,
    jwt_expired: &'static str,
    b64_syntax: &'static str,
    b64e_syntax: &'static str,
    b64d_syntax: &'static str,
    b64_invalid: &'static str,
    hash_syntax: &'static str,
    hash_unsupported: &'static str,
    uuid_syntax: &'static str,
    just_now: &'static str,
    rel_future: &'static str,
    rel_past: &'static str,
}

static CODEC_TEXT: LocaleTable<CodecText> = LocaleTable {
    zh: &CodecText {
        jwt_syntax: "/x jwt <Token>（或回复 Token 发送 /x jwt）",
        jwt_too_large: "JWT 长度超过 64 KiB 上限",
        jwt_bad_fmt: "JWT 格式有误，应为 header.payload.signature 三段式",
        jwt_bad_hdr: "JWT Header 解码失败",
        jwt_bad_pay: "JWT Payload 解码失败",
        jwt_valid: "✅ 有效 ({rel})",
        jwt_expired: "⚠️ 已过期 ({rel})",
        b64_syntax: "/x b64 <e|d> <内容>（支持回复消息，等价于 b64e / b64d）",
        b64e_syntax: "/x b64e <文本>（或回复消息）",
        b64d_syntax: "/x b64d <Base64字符串>（或回复消息）",
        b64_invalid: "无效的 Base64 编码内容",
        hash_syntax: "/x hash [sha256|sha384|sha512|crc32] <文本>",
        hash_unsupported: "不支持的摘要算法（仅支持 sha256、sha384、sha512、crc32）",
        uuid_syntax: "/x uuid [v4|v7] [数量 1~10]",
        just_now: "刚刚",
        rel_future: "{span}后",
        rel_past: "{span}前",
    },
    en: &CodecText {
        jwt_syntax: "/x jwt <Token> (or reply to a Token)",
        jwt_too_large: "JWT exceeds 64 KiB limit",
        jwt_bad_fmt: "Invalid JWT format; expected header.payload.signature",
        jwt_bad_hdr: "Failed to decode JWT header",
        jwt_bad_pay: "Failed to decode JWT payload",
        jwt_valid: "✅ Valid ({rel})",
        jwt_expired: "⚠️ Expired ({rel})",
        b64_syntax: "/x b64 <e|d> <text> (supports reply; shorthand for b64e / b64d)",
        b64e_syntax: "/x b64e <text> (or reply to a message)",
        b64d_syntax: "/x b64d <Base64 string> (or reply to a message)",
        b64_invalid: "Invalid Base64 input",
        hash_syntax: "/x hash [sha256|sha384|sha512|crc32] <text>",
        hash_unsupported: "Unsupported hash algorithm (supported: sha256, sha384, sha512, crc32)",
        uuid_syntax: "/x uuid [v4|v7] [count 1..10]",
        just_now: "just now",
        rel_future: "in {span}",
        rel_past: "{span} ago",
    },
};

pub(crate) fn run_jwt(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    let txt = ctx.text(&CODEC_TEXT);
    let raw = ctx.arg_or_ref();
    if raw.is_empty() {
        return Err(ctx.usage(txt.jwt_syntax, "/x jwt eyJhbGciOi..."));
    }
    let tok = rb_core::str_ext::strip_ascii_prefix_ignore_case(raw, "bearer ")
        .unwrap_or(raw)
        .trim();
    if tok.len() > 64 * 1024 {
        return Err(DomainError::bad_input(txt.jwt_too_large));
    }
    let parts: Vec<&str> = tok.split('.').collect();
    if parts.len() != 3 {
        return Err(DomainError::bad_input(txt.jwt_bad_fmt));
    }

    let hdr_bytes = URL_SAFE_NO_PAD
        .decode(parts[0])
        .or_else(|_| URL_SAFE.decode(parts[0]))
        .map_err(|_| DomainError::bad_input(txt.jwt_bad_hdr))?;
    let pay_bytes = URL_SAFE_NO_PAD
        .decode(parts[1])
        .or_else(|_| URL_SAFE.decode(parts[1]))
        .map_err(|_| DomainError::bad_input(txt.jwt_bad_pay))?;

    let hdr: serde_json::Map<String, serde_json::Value> =
        serde_json::from_slice(&hdr_bytes).map_err(|_| DomainError::bad_input(txt.jwt_bad_hdr))?;
    let payload: serde_json::Map<String, serde_json::Value> =
        serde_json::from_slice(&pay_bytes).map_err(|_| DomainError::bad_input(txt.jwt_bad_pay))?;

    let mut meta = Vec::new();
    for (k, v) in [
        ("alg", hdr.get("alg")),
        ("typ", hdr.get("typ")),
        ("iss", payload.get("iss")),
        ("sub", payload.get("sub")),
    ] {
        if let Some(s) = v.and_then(|val| val.as_str()).filter(|s| !s.is_empty()) {
            meta.push(format!("{k}={s}"));
        }
    }
    let mut lines = vec![if meta.is_empty() {
        "🔐 JWT".to_string()
    } else {
        format!("🔐 JWT ({})", meta.join(", "))
    }];

    if let Some(exp) = payload.get("exp").and_then(json_unix_timestamp) {
        let rel = format_rel_time(
            txt.just_now,
            txt.rel_future,
            txt.rel_past,
            ctx.now_unix.saturating_sub(exp),
        );
        let status = i18n::render(
            if exp > ctx.now_unix {
                txt.jwt_valid
            } else {
                txt.jwt_expired
            },
            &[("rel", &rel)],
        );
        lines.push(format!(
            "⏱️ exp: {} CST · {status}",
            format_shanghai_datetime(exp)
        ));
    }
    if let Ok(pretty) = serde_json::to_string_pretty(&payload) {
        lines.push(truncate_chars(&pretty, 2048).to_string());
    }
    ctx.reply(lines.join("\n"))
}

fn json_unix_timestamp(v: &serde_json::Value) -> Option<i64> {
    v.as_i64().or_else(|| {
        let f = v.as_f64()?;
        if f.is_finite()
            && f.fract() == 0.0
            && (-9_223_372_036_854_775_808.0..9_223_372_036_854_775_808.0).contains(&f)
        {
            #[allow(clippy::cast_possible_truncation)]
            Some(f as i64)
        } else {
            None
        }
    })
}

fn decode_base64_any(raw: &str, txt: &CodecText) -> Result<Vec<u8>> {
    let cleaned: std::borrow::Cow<'_, str> = if raw.bytes().any(|b| b.is_ascii_whitespace()) {
        std::borrow::Cow::Owned(raw.chars().filter(|c| !c.is_ascii_whitespace()).collect())
    } else {
        std::borrow::Cow::Borrowed(raw)
    };
    let s = cleaned.as_ref();
    STANDARD
        .decode(s)
        .or_else(|_| STANDARD_NO_PAD.decode(s))
        .or_else(|_| URL_SAFE.decode(s))
        .or_else(|_| URL_SAFE_NO_PAD.decode(s))
        .map_err(|_| DomainError::bad_input(txt.b64_invalid))
}

pub(crate) fn run_b64(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    let txt = ctx.text(&CODEC_TEXT);
    let (sub, tail) = ctx.split_arg();
    let payload = if tail.trim().is_empty() {
        ctx.inv.ref_text.trim()
    } else {
        tail.trim()
    };
    match sub.to_ascii_lowercase().as_str() {
        "e" | "enc" | "encode" => {
            if payload.is_empty() {
                return Err(ctx.usage(txt.b64_syntax, "/x b64 e hello rachibot"));
            }
            ctx.reply(STANDARD.encode(payload.as_bytes()))
        }
        "d" | "dec" | "decode" => {
            if payload.is_empty() {
                return Err(ctx.usage(txt.b64_syntax, "/x b64 d aGVsbG8="));
            }
            let decoded = decode_base64_any(payload, txt)?;
            ctx.reply(String::from_utf8_lossy(&decoded).into_owned())
        }
        _ => Err(ctx.usage(txt.b64_syntax, "/x b64 e hello · /x b64 d aGVsbG8=")),
    }
}

pub(crate) fn run_b64e(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    let txt = ctx.text(&CODEC_TEXT);
    let raw = if ctx.arg().is_empty() {
        &ctx.inv.ref_text
    } else {
        ctx.arg()
    };
    if raw.is_empty() {
        return Err(ctx.usage(txt.b64e_syntax, "/x b64e hello rachibot"));
    }
    ctx.reply(STANDARD.encode(raw.as_bytes()))
}

pub(crate) fn run_b64d(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    let txt = ctx.text(&CODEC_TEXT);
    let raw = ctx.arg_or_ref();
    if raw.is_empty() {
        return Err(ctx.usage(txt.b64d_syntax, "/x b64d aGVsbG8="));
    }
    let decoded = decode_base64_any(raw, txt)?;
    ctx.reply(String::from_utf8_lossy(&decoded).into_owned())
}

const fn crc32_ieee(bytes: &[u8]) -> u32 {
    let mut crc = !0_u32;
    let mut i = 0;
    while i < bytes.len() {
        crc ^= bytes[i] as u32;
        let mut bit = 0;
        while bit < 8 {
            crc = if (crc & 1) != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
            bit += 1;
        }
        i += 1;
    }
    !crc
}

pub(crate) fn run_hash(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    let txt = ctx.text(&CODEC_TEXT);
    let mut algo = ["sha256", "sha384", "sha512", "crc32"]
        .into_iter()
        .find(|t| ctx.has_tag(t))
        .unwrap_or("sha256");

    let (first, tail) = ctx.split_arg();
    let mut payload_text = ctx.arg();
    if matches!(
        first.to_ascii_lowercase().as_str(),
        "sha256" | "sha384" | "sha512" | "crc32"
    ) {
        algo = match first.to_ascii_lowercase().as_str() {
            "sha384" => "sha384",
            "sha512" => "sha512",
            "crc32" => "crc32",
            _ => "sha256",
        };
        payload_text = tail;
    }
    if payload_text.is_empty() {
        payload_text = &ctx.inv.ref_text;
    }
    if payload_text.is_empty() {
        return Err(ctx.usage(txt.hash_syntax, "/x hash sha256 hello"));
    }

    let out = match algo {
        "sha256" => encode_hex_lower(&Sha256::digest(payload_text.as_bytes())),
        "sha384" => encode_hex_lower(&sha2::Sha384::digest(payload_text.as_bytes())),
        "sha512" => encode_hex_lower(&Sha512::digest(payload_text.as_bytes())),
        "crc32" => format!("{:08x}", crc32_ieee(payload_text.as_bytes())),
        _ => return Err(DomainError::bad_input(txt.hash_unsupported)),
    };
    ctx.reply(out)
}

pub(crate) fn run_uuid(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    let txt = ctx.text(&CODEC_TEXT);
    let mut v4 = ctx.has_tag("v4");
    let mut count = 1_usize;
    for field in ctx.arg().split_whitespace() {
        match field.to_ascii_lowercase().as_str() {
            "v4" => v4 = true,
            "v7" => v4 = false,
            _ => {
                let Some(n) = field
                    .parse::<usize>()
                    .ok()
                    .filter(|&n| (1..=10).contains(&n))
                else {
                    return Err(ctx.usage(txt.uuid_syntax, "/x uuid v7 3"));
                };
                count = n;
            }
        }
    }
    let list: Vec<String> = (0..count)
        .map(|_| {
            if v4 {
                rb_core::media::uuid_v4()
            } else {
                rb_core::media::uuid_v7()
            }
        })
        .collect();
    ctx.reply(list.join("\n"))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use rb_core::Request;
    use rb_core::dsl::parse;
    use rb_core::i18n::Locale;

    use super::*;
    use crate::skills::TriggerKind;
    use crate::testing::test_runtime;

    #[test]
    fn jwt_hash_b64_and_crc32_work() {
        assert_eq!(crc32_ieee(b"123456789"), 0xCBF4_3926);

        let rt = test_runtime();
        let inv = parse(Request {
            qq: "u1".to_string(),
            msg: "b64e hello".to_string(),
            ..Default::default()
        })
        .unwrap();
        let ctx = SkillContext {
            rt: &rt,
            inv: &inv,
            trigger: TriggerKind::Command {
                word: "b64e",
                arg: "hello",
            },
            locale: Locale::En,
            now_unix: 1_796_947_200,
        };
        assert_eq!(
            run_b64e(ctx).unwrap(),
            SkillOutcome::Reply(rb_core::Reply::text("aGVsbG8="))
        );
        let b64_enc_ctx = SkillContext {
            trigger: TriggerKind::Command {
                word: "b64",
                arg: "e hello",
            },
            ..ctx
        };
        assert_eq!(
            run_b64(b64_enc_ctx).unwrap(),
            SkillOutcome::Reply(rb_core::Reply::text("aGVsbG8="))
        );
        let b64_dec_ctx = SkillContext {
            trigger: TriggerKind::Command {
                word: "b64",
                arg: "d aGVsbG8=",
            },
            ..ctx
        };
        assert_eq!(
            run_b64(b64_dec_ctx).unwrap(),
            SkillOutcome::Reply(rb_core::Reply::text("hello"))
        );

        let jwt_tok = format!(
            "{}.{}.sig",
            URL_SAFE_NO_PAD.encode(r#"{"alg":"HS256","typ":"JWT"}"#),
            URL_SAFE_NO_PAD.encode(r#"{"sub":"42","exp":1800000000}"#)
        );
        let jctx = SkillContext {
            trigger: TriggerKind::Command {
                word: "jwt",
                arg: &jwt_tok,
            },
            ..ctx
        };
        let SkillOutcome::Reply(rb_core::Reply::Text { text, .. }) = run_jwt(jctx).unwrap() else {
            panic!();
        };
        assert!(text.contains("alg=HS256") && text.contains("Valid"));

        let b64_ws = SkillContext {
            trigger: TriggerKind::Command {
                word: "b64",
                arg: "d aGVs\n bG8=",
            },
            ..ctx
        };
        assert_eq!(
            run_b64(b64_ws).unwrap(),
            SkillOutcome::Reply(rb_core::Reply::text("hello"))
        );

        let jwt_float_exp = format!(
            "{}.{}.sig",
            URL_SAFE_NO_PAD.encode(r#"{"alg":"HS256"}"#),
            URL_SAFE_NO_PAD.encode(r#"{"sub":"42","exp":1800000000.0}"#)
        );
        let jctx_float = SkillContext {
            trigger: TriggerKind::Command {
                word: "jwt",
                arg: &jwt_float_exp,
            },
            ..ctx
        };
        let SkillOutcome::Reply(rb_core::Reply::Text { text, .. }) = run_jwt(jctx_float).unwrap()
        else {
            panic!();
        };
        assert!(text.contains("Valid"));

        for (arg, expected_count, expected_ver) in [
            ("4", 4, '7'),
            ("7", 7, '7'),
            ("v7 4", 4, '7'),
            ("v4 7", 7, '4'),
        ] {
            let uctx = SkillContext {
                trigger: TriggerKind::Command { word: "uuid", arg },
                ..ctx
            };
            let SkillOutcome::Reply(rb_core::Reply::Text { text, .. }) = run_uuid(uctx).unwrap()
            else {
                panic!();
            };
            let lines: Vec<&str> = text.lines().collect();
            assert_eq!(lines.len(), expected_count, "arg={arg}");
            assert!(
                lines
                    .iter()
                    .all(|line| line.len() == 36 && line.chars().nth(14) == Some(expected_ver)),
                "unexpected UUID versions for arg={arg}: {text}"
            );
        }

        let bearer_upper = format!("BEARER {jwt_tok}");
        let jctx_bearer = SkillContext {
            trigger: TriggerKind::Command {
                word: "jwt",
                arg: &bearer_upper,
            },
            ..ctx
        };
        let SkillOutcome::Reply(rb_core::Reply::Text { text, .. }) = run_jwt(jctx_bearer).unwrap()
        else {
            panic!();
        };
        assert!(text.contains("alg=HS256") && text.contains("Valid"));
    }
}
