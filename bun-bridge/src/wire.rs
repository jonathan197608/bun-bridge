//! 定长二进制协议（与 `wire.ts` 逐字节一致，全部小端）。
//!
//! 帧 = len(u32, 不含自身) + body；body 前 16 B 定长头：
//!   0 kind   u8   1=REQ 2=RES 3=NOTI 4=ACK
//!   1 nargs  u8   仅 REQ/NOTI
//!   2 mi     u16  方法下标
//!   4 id     u32  调用号（父奇子偶），ACK=0
//!   8 rkind  u8   仅 RES：0=none 1=s 2=j 3=b 4=err
//!   9..15 保留
//!
//! REQ/NOTI 体：vals[8×nargs] 紧接头部，types[nargs] 在帧尾
//! RES    体：slot u32 | len u32 | mlen u16 | pad u16 | msg[mlen]
//! ACK    体：n u32 | slot u32 × n
//! HI     体：count u16 | count × (nlen u16|name|plen u16|params|rlen u16|ret)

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

/// 错误消息上限（UTF-8 字节）：超了自动截断并按字符边界收尾，防止业务把大字符串塞进 message
pub const ERR_MSG_MAX: usize = 512;

fn cut_msg(msg: &[u8]) -> Vec<u8> {
    if msg.len() <= ERR_MSG_MAX {
        return msg.to_vec();
    }
    let mut cut = ERR_MSG_MAX - 3;
    while cut > 0 && (msg[cut] & 0xc0) == 0x80 {
        cut -= 1; // 回退到 UTF-8 字符起点，绝不切出半个字符
    }
    let mut out = msg[..cut].to_vec();
    out.extend_from_slice("…".as_bytes());
    out
}

/// 本端方法表的一项：名字 + 参数签名 + 返回签名（签名只用于启动期一致性校验）
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SigEntry {
    pub name: String,
    /// 每个字符一个参数类型：s 字符串 / y 字节 / n 数字 / b 布尔 / z null；空串 = 无参
    pub params: String,
    /// s 字符串 / j JSON 值 / b 裸字节 / v 空（null）
    pub ret: String,
}

/// HI：把本端方法表整个发过去（名字都很短，直接内联，不走 arena）
pub fn build_hi(entries: &[SigEntry]) -> Vec<u8> {
    let mut body = Vec::with_capacity(64);
    body.extend_from_slice(&[0u8; HEAD]);
    body[0] = KIND_HI;
    body.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    for e in entries {
        for part in [&e.name, &e.params, &e.ret] {
            let b = part.as_bytes();
            let n = b.len().min(65535);
            body.extend_from_slice(&(n as u16).to_le_bytes());
            body.extend_from_slice(&b[..n]);
        }
    }
    let mut out = Vec::with_capacity(4 + body.len());
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(&body);
    out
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

/// REQ / NOTI：vals 由调用方按 types 填好（数字 f64 位模式，描述符 slot+len）
pub fn build_call(kind: u8, mi: u16, id: u32, types: &[u8], vals: &[u8]) -> Vec<u8> {
    let n = types.len();
    let mut out = Vec::with_capacity(4 + HEAD + vals.len() + n);
    out.extend_from_slice(&((HEAD + vals.len() + n) as u32).to_le_bytes());
    out.push(kind);
    out.push(n as u8);
    out.extend_from_slice(&mi.to_le_bytes());
    out.extend_from_slice(&id.to_le_bytes());
    out.push(0); // rkind
    out.extend_from_slice(&[0u8; 7]);
    out.extend_from_slice(vals);
    out.extend_from_slice(types);
    out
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
    out.extend_from_slice(&[0u8; 15]); // 头其余字段全 0，凑满 16 B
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
    let n = u32::from_le_bytes(body[HEAD..HEAD + 4].try_into().unwrap()) as usize;
    let mut v = Vec::with_capacity(n);
    for i in 0..n {
        let o = HEAD + 4 + 4 * i;
        if o + 4 > body.len() {
            break;
        }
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

    /// 中文目录名/文件名会拼进方法名，UTF-8 下 3 字节/字。旧的长度字段是 u8，
    /// 超过 255 字节会静默截断；这里锁住 >255 字节也能完整往返。
    #[test]
    fn hi_roundtrip_long_cjk_name() {
        let long = format!("{}.求和", "数据处理与订单导出模块".repeat(10)); // 60 字 ≈ 180B + 6B
        assert!(long.len() > 255, "用例得足够长，len={}", long.len());
        let entries = vec![sig(&long), sig("api.add")];
        let frame = build_hi(&entries);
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
        let entries = vec![sig("api.add"), sig("数据处理.订单导出.打招呼")];
        let frame = build_hi(&entries);
        let back = parse_hi(&frame[4..]).unwrap();
        assert_eq!(back, entries);
    }
}
