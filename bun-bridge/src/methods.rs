//! 本端方法表：**只声明本端实现了什么**，两侧允许不同。
//! 启动时用 HI 帧交换（名字 + 参数签名 + 返回签名），双方各自取并集按名字字典序编号，
//! 之后线上只传下标 mi。协议层不认识任何具体方法名。
//!
//! 签名只用于启动期一致性校验与文档：
//!   params 每个字符一个参数类型：s 字符串 / y 字节 / n 数字 / b 布尔 / z null（空串 = 无参）
//!   ret    s 字符串 / j JSON 值 / b 裸字节 / v 空（null）

use crate::wire::SigEntry;

/// 并集编号：两侧拿到同一组表就算出同一份 mi（名字限定 ASCII，JS 与 Rust 排序一致）
pub fn build_index(
    local: &[SigEntry],
    peer: &[SigEntry],
) -> (Vec<String>, std::collections::HashMap<String, u16>) {
    let mut names: Vec<String> = local.iter().chain(peer.iter()).map(|e| e.name.clone()).collect();
    names.sort();
    names.dedup();
    let idx = names
        .iter()
        .enumerate()
        .map(|(i, n)| (n.clone(), i as u16))
        .collect();
    (names, idx)
}
