//! Fixed-length binary protocol (byte-for-byte identical to `wire.ts`, all little-endian).
//!
//! Frame = len(u32, excluding itself) + body; the body starts with a 16-byte fixed header:
//!   0 kind   u8   1=REQ 2=RES 3=NOTI 4=ACK
//!   1 nargs  u8   REQ/NOTI only
//!   2 mi     u16  method index
//!   4 id     u32  call id (parent odd, child even); ACK uses 0
//!   8 rkind  u8   RES only: 0=none 1=s 2=j 3=b 4=err
//!   9..15 reserved
//!
//! REQ/NOTI body: vals[8*nargs] right after the header, types[nargs] at the end of the frame
//! RES    body: slot u32 | len u32 | mlen u16 | pad u16 | msg[mlen]
//! ACK    body: n u32 | slot u32 * n
//! HI     body: count u16 | count * (nlen u16|name|plen u16|params|rlen u16|ret)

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

/// Error message cap (UTF-8 bytes); longer messages are truncated on a char boundary so a stray payload cannot bloat it
pub const ERR_MSG_MAX: usize = 512;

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

/// HI: ship the whole local method table (names are short, so they are inlined rather than sent via the arena).
/// Fails instead of silently truncating any u16 length field or the u16 entry count.
pub fn build_hi(entries: &[SigEntry]) -> Result<Vec<u8>, String> {
    let count = u16::try_from(entries.len()).map_err(|_| "too many methods for HI (max 65535)")?;
    let mut body = Vec::with_capacity(64);
    body.extend_from_slice(&[0u8; HEAD]);
    body[0] = KIND_HI;
    body.extend_from_slice(&count.to_le_bytes());
    for e in entries {
        for part in [&e.name, &e.params, &e.ret] {
            let b = part.as_bytes();
            let n = u16::try_from(b.len())
                .map_err(|_| format!("HI field too long ({} bytes, max 65535): {part}", b.len()))?;
            body.extend_from_slice(&n.to_le_bytes());
            body.extend_from_slice(b);
        }
    }
    let mut out = Vec::with_capacity(4 + body.len());
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(&body);
    Ok(out)
}

pub fn parse_hi(body: &[u8]) -> Option<Vec<SigEntry>> {
    if body.len() < HEAD + 2 {
        return None;
    }
    let n = u16::from_le_bytes([body[HEAD], body[HEAD + 1]]) as usize;
    let mut out = Vec::with_capacity(n);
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
        out.push(SigEntry { name, params, ret });
    }
    Some(out)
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
    if body.len() < base + 12 + mlen {
        return None;
    }
    Some(Res {
        rkind: body[8],
        slot: u32::from_le_bytes(body[base..base + 4].try_into().ok()?),
        len: u32::from_le_bytes(body[base + 4..base + 8].try_into().ok()?),
        msg: &body[base + 12..base + 12 + mlen],
    })
}

pub fn parse_ack(body: &[u8]) -> Vec<u32> {
    if body.len() < HEAD + 4 {
        return Vec::new();
    }
    // The count is untrusted; never allocate more than the frame can actually hold.
    let max = (body.len() - (HEAD + 4)) / 4;
    let n = (u32::from_le_bytes(body[HEAD..HEAD + 4].try_into().unwrap()) as usize).min(max);
    let mut v = Vec::with_capacity(n);
    for i in 0..n {
        let o = HEAD + 4 + 4 * i;
        v.push(u32::from_le_bytes(body[o..o + 4].try_into().unwrap()));
    }
    v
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
}
