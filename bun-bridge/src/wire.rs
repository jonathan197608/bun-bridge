//! Fixed-length binary protocol (byte-for-byte identical to `wire.ts`, all little-endian).
//!
//! Frame = len(u32, excluding itself) + body; the body starts with a 16-byte fixed header:
//!   0 kind   u8   1=REQ 2=RES 3=NOTI 4=ACK
//!   1 nargs  u8   REQ/NOTI only
//!   2 mi     u16  method index
//!   4 id     u32  call id (parent odd, child even); ACK uses 0
//!   8 rkind  u8   RES only: 0=none 1=s 2=j 3=b 4=err
//!   9       flags HI only: bit 0 = HI_FLAG_GLOBALS (read-only globals appended below)
//!   10..15 reserved
//!
//! REQ/NOTI body: vals[8*nargs] right after the header, types[nargs] at the end of the frame
//! RES    body: slot u32 | len u32 | mlen u16 | pad u16 | msg[mlen]
//! ACK    body: n u32 | slot u32 * n
//! HI     body: count u16 | count * (nlen u16|name|plen u16|params|rlen u16|ret)
//!              [if HI_FLAG_GLOBALS] gcount u16 | gcount * (nlen u16|name|ro u8|vlen u32|json)
//! Globals are strictly parent -> child (one-way), and `ro` must be 1.

pub const KIND_REQ: u8 = 1;
pub const KIND_RES: u8 = 2;
pub const KIND_NOTI: u8 = 3;
pub const KIND_ACK: u8 = 4;
pub const KIND_HI: u8 = 5;

pub const RT_NONE: u8 = 0;
pub const RT_S: u8 = 1;
pub const RT_J: u8 = 2;
pub const RT_B: u8 = 3;
pub const RT_ERR: u8 = 4;

pub const AT_S: u8 = 0;
pub const AT_Y: u8 = 1;
pub const AT_N: u8 = 2;
pub const AT_B: u8 = 3;
pub const AT_Z: u8 = 4;

pub const HEAD: usize = 16;

/// HI flag: the frame carries a parent -> child read-only globals section after the method table.
pub const HI_FLAG_GLOBALS: u8 = 0x01;
/// `ro` byte of every pushed global; the child rejects anything else.
pub const GLOBAL_RO: u8 = 1;
/// Sentinel in the child's `GLOBAL_WRITES` list for a dynamic `globalThis[key]` write.
pub const GLOBAL_WRITE_ANY: &str = "*";
pub const MAX_GLOBALS: usize = 1024;
pub const MAX_GLOBAL_NAME: usize = 256;
pub const MAX_GLOBAL_VALUE: usize = 1 << 20;
/// Total serialized globals payload cap, so the HI frame never stalls the handshake.
pub const MAX_GLOBALS_TOTAL: usize = 4 << 20;
/// Max frame body (excluding the 4-byte length prefix); matches `makeDecoder`.
pub const MAX_FRAME_BODY: usize = 64 << 20;

/// Error message cap (UTF-8 bytes); longer messages are truncated on a char boundary so a stray payload cannot bloat it
pub const ERR_MSG_MAX: usize = 512;

/// One read-only global variable pushed by the parent during HI negotiation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReadonlyGlobal {
    pub name: String,
    /// Must be `GLOBAL_RO`; carried explicitly so the child can verify it on the wire.
    pub ro: u8,
    pub value: serde_json::Value,
}

/// Names that must never be installed on `globalThis` (prototype-pollution / reserved globals).
pub fn valid_global_name(name: &str) -> bool {
    if name.is_empty() || name.len() > MAX_GLOBAL_NAME {
        return false;
    }
    if matches!(name, "__proto__" | "prototype" | "constructor" | "globalThis") {
        return false;
    }
    let b = name.as_bytes();
    (b[0].is_ascii_alphabetic() || b[0] == b'_' || b[0] == b'$')
        && b[1..]
            .iter()
            .all(|c| c.is_ascii_alphanumeric() || *c == b'_' || *c == b'$')
}

fn cut_msg(msg: &[u8]) -> Vec<u8> {
    if msg.len() <= ERR_MSG_MAX {
        return msg.to_vec();
    }
    let mut cut = ERR_MSG_MAX - 3;
    while cut > 0 && (msg[cut] & 0xc0) == 0x80 {
        cut -= 1; // back off to a UTF-8 char boundary; never split a character
    }
    let mut out = msg[..cut].to_vec();
    out.extend_from_slice("…".as_bytes());
    out
}

/// One entry of the local method table: name + param sig + return sig (signatures only serve startup checks)
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SigEntry {
    pub name: String,
    /// One char per argument: s string / y bytes / n number / b bool / z null; empty = no args
    pub params: String,
    /// s string / j JSON value / b raw bytes / v void (null)
    pub ret: String,
}

/// Validate a method-table entry both before sending HI and after receiving it.
/// The wire is self-describing at runtime, but malformed names/signatures must never enter the
/// negotiated union: they would make the two sides disagree about the method surface.
pub fn valid_sig_entry(e: &SigEntry) -> bool {
    !e.name.is_empty()
        && e.name.len() <= 4096
        && e.params.len() <= 4096
        && e.params.bytes().all(|c| matches!(c, b's' | b'y' | b'n' | b'b' | b'z'))
        && e.ret.len() == 1
        && matches!(e.ret.as_bytes()[0], b's' | b'j' | b'b' | b'v')
}

/// HI: ship the whole local method table (names are short, so they are inlined rather than sent via the arena),
/// plus optional read-only globals pushed one-way by the parent.
/// Fails instead of silently truncating any u16 length field or the u16 entry count.
pub fn build_hi(entries: &[SigEntry]) -> Result<Vec<u8>, String> {
    build_hi_with_globals(entries, &[])
}

pub fn build_hi_with_globals(
    entries: &[SigEntry],
    globals: &[ReadonlyGlobal],
) -> Result<Vec<u8>, String> {
    let count = u16::try_from(entries.len()).map_err(|_| "too many methods for HI (max 65535)")?;
    if globals.len() > MAX_GLOBALS {
        return Err(format!("too many readonly globals for HI (max {MAX_GLOBALS})"));
    }
    let mut gparts: Vec<Vec<u8>> = Vec::with_capacity(globals.len());
    let mut gbytes = 0usize;
    let mut global_names = std::collections::HashSet::with_capacity(globals.len());
    let mut entry_names = std::collections::HashSet::with_capacity(entries.len());
    for e in entries {
        if !valid_sig_entry(e) {
            return Err(format!("invalid HI method entry: {:?}", e.name));
        }
        if !entry_names.insert(&e.name) {
            return Err(format!("duplicate method in HI: `{}`", e.name));
        }
    }
    for g in globals {
        if !global_names.insert(&g.name) {
            return Err(format!("duplicate readonly global: `{}`", g.name));
        }
        if g.ro != GLOBAL_RO {
            return Err(format!("readonly global `{}` must set ro=1", g.name));
        }
        if !valid_global_name(&g.name) {
            return Err(format!("invalid readonly global name: `{}`", g.name));
        }
        let n = g.name.as_bytes();
        let nlen = u16::try_from(n.len()).map_err(|_| format!("readonly global name too long: {}", g.name))?;
        let v = serde_json::to_vec(&g.value).map_err(|e| format!("readonly global `{}`: {e}", g.name))?;
        if v.len() > MAX_GLOBAL_VALUE {
            return Err(format!(
                "readonly global `{}` value too large ({} > {MAX_GLOBAL_VALUE} bytes)",
                g.name,
                v.len()
            ));
        }
        gbytes += v.len();
        if gbytes > MAX_GLOBALS_TOTAL {
            return Err(format!("readonly globals total exceeds {MAX_GLOBALS_TOTAL} bytes"));
        }
        let vlen = u32::try_from(v.len()).map_err(|_| "readonly global value too large")?;
        let mut item = Vec::with_capacity(2 + n.len() + 1 + 4 + v.len());
        item.extend_from_slice(&nlen.to_le_bytes());
        item.extend_from_slice(n);
        item.push(g.ro);
        item.extend_from_slice(&vlen.to_le_bytes());
        item.extend_from_slice(&v);
        gparts.push(item);
    }
    let mut body = Vec::with_capacity(64 + gbytes);
    body.extend_from_slice(&[0u8; HEAD]);
    body[0] = KIND_HI;
    if !globals.is_empty() {
        body[9] = HI_FLAG_GLOBALS;
    }
    body.extend_from_slice(&count.to_le_bytes());
    for e in entries {
        for part in [&e.name, &e.params, &e.ret] {
            let b = part.as_bytes();
            let n = u16::try_from(b.len())
                .map_err(|_| format!("HI field too long ({} bytes, max 65535): {part}", b.len()))?;
            // Bound the body as it grows instead of allocating up to ~800 MiB before failing.
            if body.len().saturating_add(2 + b.len()) > MAX_FRAME_BODY {
                return Err(format!("HI frame too large (max {MAX_FRAME_BODY} bytes)"));
            }
            body.extend_from_slice(&n.to_le_bytes());
            body.extend_from_slice(b);
        }
    }
    if !globals.is_empty() {
        let gc = u16::try_from(gparts.len()).map_err(|_| "too many readonly globals for HI")?;
        body.extend_from_slice(&gc.to_le_bytes());
        for item in gparts {
            body.extend_from_slice(&item);
        }
    }
    if body.len() > MAX_FRAME_BODY {
        return Err(format!("HI frame too large ({} > {MAX_FRAME_BODY} bytes)", body.len()));
    }
    let mut out = Vec::with_capacity(4 + body.len());
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(&body);
    Ok(out)
}

/// Parent-side HI parse: globals are one-way parent -> child, so a child that sends HI_FLAG_GLOBALS
/// is rejected instead of silently ignored.
pub fn parse_hi(body: &[u8]) -> Option<Vec<SigEntry>> {
    parse_hi_with_globals(body, false).map(|(entries, _)| entries)
}

/// Parse a HI body. `allow_globals=true` is for the child (or protocol tests); returns
/// `(method entries, read-only globals)`. Fail-closes on unknown flags, truncation,
/// invalid UTF-8/JSON, non-readonly `ro`, or trailing bytes.
pub fn parse_hi_with_globals(
    body: &[u8],
    allow_globals: bool,
) -> Option<(Vec<SigEntry>, Vec<ReadonlyGlobal>)> {
    if body.len() < HEAD + 2 {
        return None;
    }
    let flags = body[9];
    if flags & !HI_FLAG_GLOBALS != 0 {
        return None;
    }
    let has_globals = flags & HI_FLAG_GLOBALS != 0;
    if has_globals && !allow_globals {
        return None;
    }
    let n = u16::from_le_bytes([body[HEAD], body[HEAD + 1]]) as usize;
    let mut out = Vec::with_capacity(n);
    let mut names = std::collections::HashSet::with_capacity(n);
    let mut o = HEAD + 2;
    let take = |o: &mut usize| -> Option<String> {
        let l = u16::from_le_bytes([*body.get(*o)?, *body.get(*o + 1)?]) as usize;
        *o += 2;
        let s = std::str::from_utf8(body.get(*o..*o + l)?).ok()?.to_owned();
        *o += l;
        Some(s)
    };
    for _ in 0..n {
        let name = take(&mut o)?;
        let params = take(&mut o)?;
        let ret = take(&mut o)?;
        let entry = SigEntry { name, params, ret };
        if !valid_sig_entry(&entry) || !names.insert(entry.name.clone()) {
            return None;
        }
        out.push(entry);
    }
    let globals = if has_globals {
        if o + 2 > body.len() {
            return None;
        }
        let gn = u16::from_le_bytes([body[o], body[o + 1]]) as usize;
        o += 2;
        if gn > MAX_GLOBALS {
            return None;
        }
        let mut g = Vec::with_capacity(gn);
        let mut total = 0usize;
        let mut global_names = std::collections::HashSet::with_capacity(gn);
        for _ in 0..gn {
            let name = take(&mut o)?;
            if !valid_global_name(&name) || !global_names.insert(name.clone()) {
                return None;
            }
            let ro = *body.get(o)?;
            if ro != GLOBAL_RO {
                return None;
            }
            o += 1;
            let vlen = u32::from_le_bytes(body.get(o..o + 4)?.try_into().ok()?) as usize;
            o += 4;
            if vlen > MAX_GLOBAL_VALUE {
                return None;
            }
            let raw = body.get(o..o + vlen)?;
            o += vlen;
            total += vlen;
            if total > MAX_GLOBALS_TOTAL {
                return None;
            }
            let value = serde_json::from_slice::<serde_json::Value>(raw).ok()?;
            g.push(ReadonlyGlobal { name, ro, value });
        }
        g
    } else {
        Vec::new()
    };
    if o != body.len() {
        return None;
    }
    Some((out, globals))
}

pub struct Hdr {
    pub kind: u8,
    pub nargs: u8,
    pub mi: u16,
    pub id: u32,
    pub rkind: u8,
}

pub fn parse_hdr(body: &[u8]) -> Option<Hdr> {
    if body.len() < HEAD {
        return None;
    }
    Some(Hdr {
        kind: body[0],
        nargs: body[1],
        mi: u16::from_le_bytes([body[2], body[3]]),
        id: u32::from_le_bytes([body[4], body[5], body[6], body[7]]),
        rkind: body[8],
    })
}

/// REQ / NOTI: the caller fills vals according to types (numbers as f64 bit patterns, descriptors as slot+len).
/// Rejects >255 arguments rather than truncating `nargs` to u8.
pub fn build_call(kind: u8, mi: u16, id: u32, types: &[u8], vals: &[u8]) -> Result<Vec<u8>, String> {
    let n = u8::try_from(types.len()).map_err(|_| format!("too many arguments ({}, max 255)", types.len()))?;
    if vals.len() != 8 * types.len() {
        return Err(format!("vals length {} != 8 * nargs {}", vals.len(), types.len()));
    }
    let mut out = Vec::with_capacity(4 + HEAD + vals.len() + types.len());
    out.extend_from_slice(&((HEAD + vals.len() + types.len()) as u32).to_le_bytes());
    out.push(kind);
    out.push(n);
    out.extend_from_slice(&mi.to_le_bytes());
    out.extend_from_slice(&id.to_le_bytes());
    out.push(0); // rkind
    out.extend_from_slice(&[0u8; 7]);
    out.extend_from_slice(vals);
    out.extend_from_slice(types);
    Ok(out)
}

pub fn build_res(id: u32, rkind: u8, slot: u32, len: u32, msg: &[u8]) -> Vec<u8> {
    let msg = cut_msg(msg);
    let msg = &msg[..];
    let mlen = msg.len().min(0xffff);
    let mut out = Vec::with_capacity(4 + HEAD + 12 + mlen);
    out.extend_from_slice(&((HEAD + 12 + mlen) as u32).to_le_bytes());
    out.push(KIND_RES);
    out.push(0);
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&id.to_le_bytes());
    out.push(rkind);
    out.extend_from_slice(&[0u8; 7]);
    out.extend_from_slice(&slot.to_le_bytes());
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(&(mlen as u16).to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&msg[..mlen]);
    out
}

pub fn build_ack(slots: &[u32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + HEAD + 4 + 4 * slots.len());
    out.extend_from_slice(&((HEAD + 4 + 4 * slots.len()) as u32).to_le_bytes());
    out.push(KIND_ACK);
    out.extend_from_slice(&[0u8; 15]); // zero the rest of the header to fill 16 B
    out.extend_from_slice(&(slots.len() as u32).to_le_bytes());
    for s in slots {
        out.extend_from_slice(&s.to_le_bytes());
    }
    out
}

pub struct Res<'a> {
    pub rkind: u8,
    pub slot: u32,
    pub len: u32,
    pub msg: &'a [u8],
}

pub fn parse_res(body: &[u8]) -> Option<Res<'_>> {
    let base = HEAD;
    if body.len() < base + 12 {
        return None;
    }
    let mlen = u16::from_le_bytes([body[base + 8], body[base + 9]]) as usize;
    // Like REQ/NOTI/HI, a RES frame must be exact: trailing bytes signal a malformed or forged frame.
    if body.len() != base + 12 + mlen {
        return None;
    }
    Some(Res {
        rkind: body[8],
        slot: u32::from_le_bytes(body[base..base + 4].try_into().ok()?),
        len: u32::from_le_bytes(body[base + 4..base + 8].try_into().ok()?),
        msg: &body[base + 12..base + 12 + mlen],
    })
}

/// Parse an ACK body. Like REQ/NOTI/HI/RES, the frame must be exact: a truncated or
/// padded ACK signals a malformed or forged frame and must fail closed instead of
/// silently clamping the count or ignoring trailing bytes.
pub fn parse_ack(body: &[u8]) -> Option<Vec<u32>> {
    if body.len() < HEAD + 4 {
        return None;
    }
    let n = u32::from_le_bytes(body[HEAD..HEAD + 4].try_into().ok()?) as usize;
    if body.len() != HEAD + 4 + n.checked_mul(4)? {
        return None;
    }
    let mut v = Vec::with_capacity(n);
    for i in 0..n {
        let o = HEAD + 4 + 4 * i;
        v.push(u32::from_le_bytes(body[o..o + 4].try_into().ok()?));
    }
    Some(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sig(name: &str) -> SigEntry {
        SigEntry {
            name: name.to_string(),
            params: "ns".to_string(),
            ret: "s".to_string(),
        }
    }

    /// CJK directory and file names end up in method names at 3 bytes per char, while the length field used to be u8;
    /// anything past 255 bytes was silently truncated. This locks in a full round trip beyond 255 bytes.
    #[test]
    fn hi_roundtrip_long_cjk_name() {
        let long = format!("{}.求和", "示例目录与演示模块".repeat(10)); // 60 chars, 180 B + 6 B
        assert!(long.len() > 255, "test case must exceed 255 bytes, len={}", long.len());
        let entries = vec![sig(&long), sig("api.add")];
        let frame = build_hi(&entries).unwrap();
        let body = &frame[4..];
        let back = parse_hi(body).expect("parse_hi");
        assert_eq!(back.len(), 2);
        assert_eq!(back[0].name, long);
        assert_eq!(back[0].params, "ns");
        assert_eq!(back[0].ret, "s");
        assert_eq!(back[1].name, "api.add");
    }

    #[test]
    fn hi_roundtrip_plain() {
        let entries = vec![sig("api.add"), sig("示例目录.演示模块.打招呼")];
        let frame = build_hi(&entries).unwrap();
        let back = parse_hi(&frame[4..]).unwrap();
        assert_eq!(back, entries);
    }

    fn g(name: &str, value: serde_json::Value) -> ReadonlyGlobal {
        ReadonlyGlobal { name: name.into(), ro: GLOBAL_RO, value }
    }

    #[test]
    fn hi_roundtrip_readonly_globals_and_one_way_enforcement() {
        let entries = vec![sig("api.add")];
        let globals = vec![
            g("CONFIG", serde_json::json!({ "env": "prod", "retries": 3, "list": [1, true, null] })),
            g("$label", serde_json::json!("中文值")),
        ];
        let frame = build_hi_with_globals(&entries, &globals).unwrap();
        let body = &frame[4..];
        assert_eq!(body[9], HI_FLAG_GLOBALS);
        // Parent parse rejects globals pushed by the child (one-way only).
        assert!(parse_hi(body).is_none());
        let back = parse_hi_with_globals(body, true).unwrap();
        assert_eq!(back, (entries, globals));
    }

    #[test]
    fn res_rejects_trailing_bytes() {
        let frame = build_res(7, RT_ERR, 0, 0, b"boom");
        let body = &frame[4..];
        assert!(parse_res(body).is_some());
        let mut padded = body.to_vec();
        padded.push(0);
        assert!(parse_res(&padded).is_none(), "RES with trailing bytes must fail closed");
    }

    #[test]
    fn ack_is_exact_length() {
        let frame = build_ack(&[1, 2]);
        let body = &frame[4..];
        assert_eq!(parse_ack(body), Some(vec![1, 2]));
        let mut padded = body.to_vec();
        padded.extend_from_slice(&[0; 4]);
        assert!(parse_ack(&padded).is_none(), "ACK with trailing bytes must fail closed");
        assert!(parse_ack(&body[..body.len() - 4]).is_none(), "truncated ACK must fail closed");
        let mut inflated = body.to_vec();
        inflated[HEAD..HEAD + 4].copy_from_slice(&99u32.to_le_bytes());
        assert!(parse_ack(&inflated).is_none(), "inflated ACK count must fail closed");
    }

    #[test]
    fn hi_frame_body_is_bounded() {
        let big = SigEntry {
            name: "m".into(),
            params: "s".repeat(4096),
            ret: "j".into(),
        };
        let entries: Vec<_> = (0..6000).map(|_| big.clone()).collect();
        assert!(build_hi(&entries).is_err(), "HI > MAX_FRAME_BODY must fail closed");
    }

    #[test]
    fn hi_rejects_invalid_or_duplicate_method_entries() {
        let bad = SigEntry { name: "a".into(), params: "".into(), ret: "sv".into() };
        assert!(build_hi(&[bad]).is_err());
        assert!(build_hi(&[sig("a"), sig("a")]).is_err());

        let frame = build_hi(&[sig("a")]).unwrap();
        let mut body = frame[4..].to_vec();
        // count(2) + nlen(2) + name(1) + plen(2) + params(2) + rlen(2) -> ret byte
        body[HEAD + 2 + 2 + 1 + 2 + 2 + 2] = b'x';
        assert!(parse_hi(&body).is_none());
    }

    #[test]
    fn hi_rejects_duplicate_globals_on_build_and_parse() {
        let globals = vec![g("X", serde_json::json!(1)), g("X", serde_json::json!(2))];
        assert!(build_hi_with_globals(&[], &globals).is_err());

        let mut body = vec![0u8; HEAD];
        body[0] = KIND_HI;
        body[9] = HI_FLAG_GLOBALS;
        body.extend_from_slice(&0u16.to_le_bytes()); // no methods
        body.extend_from_slice(&2u16.to_le_bytes()); // two globals
        for _ in 0..2 {
            body.extend_from_slice(&1u16.to_le_bytes());
            body.push(b'X');
            body.push(GLOBAL_RO);
            body.extend_from_slice(&1u32.to_le_bytes());
            body.push(b'1');
        }
        assert!(parse_hi_with_globals(&body, true).is_none());
    }

    #[test]
    fn hi_rejects_non_readonly_or_invalid_globals() {
        let mut bad = g("X", serde_json::json!(1));
        bad.ro = 0;
        assert!(build_hi_with_globals(&[], &[bad]).is_err());
        for name in ["", "__proto__", "prototype", "constructor", "globalThis", "1bad", "a-b", &"a".repeat(257)] {
            assert!(!valid_global_name(name), "{name}");
            assert!(build_hi_with_globals(&[], &[g(name, serde_json::json!(1))]).is_err());
        }
        // Trailing garbage and an oversized value must fail-close on parse.
        let frame = build_hi_with_globals(&[], &[g("X", serde_json::json!(1))]).unwrap();
        let mut body = frame[4..].to_vec();
        body.push(0);
        assert!(parse_hi_with_globals(&body, true).is_none());
        let mut body = frame[4..].to_vec();
        let vpos = body.len() - 1;
        body[vpos] = b'"'; // invalid JSON
        assert!(parse_hi_with_globals(&body, true).is_none());
    }
}
