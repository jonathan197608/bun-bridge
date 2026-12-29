//! Regression tests for audit findings (handshake EOF, slot ACKs, shm safety, registration, ordering, lifecycle).

use bun_bridge::{handler, methods, rpc::{Out, Peer}, shm::Shm, wire};
use serde_json::json;
#[cfg(unix)]
use std::os::unix::fs::{FileExt, PermissionsExt};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[cfg(unix)]
#[tokio::test]
async fn child_eof_ends_handshake_immediately() {
    let script = "/tmp/bb-regress-eof.sh";
    std::fs::write(script, "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(script, std::fs::Permissions::from_mode(0o755)).unwrap();

    let mut cfg = bun_bridge::BridgeConfig::default();
    cfg.child = script.into();
    cfg.shm_path = Some("/tmp/bb-regress-eof.shm".into());
    cfg.timeout = Duration::from_secs(10);
    let bridge = bun_bridge::Bridge::start_with(cfg).await.unwrap();

    let t = Instant::now();
    let err = bridge.wait_ready().await.unwrap_err();
    assert!(
        t.elapsed() < Duration::from_secs(2),
        "handshake waited {:?} on immediate EOF",
        t.elapsed()
    );
    assert!(err.message.contains("channel closed"), "{err}");
}

#[cfg(unix)]
#[tokio::test]
async fn decode_error_acks_every_claimed_slot() {
    let path = "/tmp/bb-regress-decode.shm";
    let shm = Arc::new(Shm::create(path, 1024, 8).unwrap());
    // Parent's peer region starts at HEAD + slot_count * slot_size
    let peer_off = 64 + 8 * 1024;
    let f = std::fs::OpenOptions::new().write(true).open(path).unwrap();
    f.write_at(&[0xff, 0xfe], peer_off as u64).unwrap();
    drop(f);

    let (peer, mut rx) = Peer::new("rust-parent", 16, Some(shm.clone()), 1);
    // One AT_S arg (slot 0, len 2) + one AT_Y arg (slot 1, len 3)
    let mut vals = vec![0u8; 16];
    vals[0..4].copy_from_slice(&0u32.to_le_bytes()); // AT_S slot 0
    vals[4..8].copy_from_slice(&2u32.to_le_bytes());
    vals[8..12].copy_from_slice(&1u32.to_le_bytes()); // AT_Y slot 1
    vals[12..16].copy_from_slice(&3u32.to_le_bytes());
    let frame = wire::build_call(wire::KIND_REQ, 0, 1, &[wire::AT_S, wire::AT_Y], &vals).unwrap();
    peer.dispatch(frame[4..].to_vec());

    // FreeQ pushes ACKs from a spawned task; give it a moment to drain.
    let mut acked = Vec::new();
    for _ in 0..40 {
        while let Ok(f) = rx.try_recv() {
            if f[4] == wire::KIND_ACK {
                acked.extend(wire::parse_ack(&f[4..]).unwrap());
            }
        }
        if !acked.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    acked.sort_unstable();
    assert_eq!(acked, vec![0, 1], "decode error must ACK both claimed slots");
}

#[cfg(unix)]
#[test]
fn shm_create_uses_0600_and_rejects_symlink() {
    let p = "/tmp/bb-regress-perm.shm";
    let _ = std::fs::remove_file(p);
    let shm = Shm::create(p, 1024, 8).unwrap();
    drop(shm);
    #[cfg(target_os = "macos")]
    let mode = std::os::macos::fs::MetadataExt::st_mode(&std::fs::metadata(p).unwrap()) & 0o777;
    #[cfg(target_os = "linux")]
    let mode = std::os::linux::fs::MetadataExt::st_mode(&std::fs::metadata(p).unwrap()) & 0o777;
    assert_eq!(mode, 0o600, "shm must not be group/world readable");

    let link = "/tmp/bb-regress-link.shm";
    let _ = std::fs::remove_file(link);
    std::os::unix::fs::symlink(p, link).unwrap();
    assert!(Shm::create(link, 1024, 8).is_err(), "create must not follow symlinks");
    assert!(Shm::open(link).is_err(), "open must not follow symlinks");
    let _ = std::fs::remove_file(link);
    let _ = std::fs::remove_file(p);
}

#[cfg(unix)]
#[test]
fn shm_open_validates_header_and_layout() {
    let p = "/tmp/bb-regress-bad.shm";
    std::fs::write(p, b"RSHM").unwrap();
    assert!(Shm::open(p).is_err(), "4-byte file must not panic");

    // Valid magic + version, but absurd slot_count and mismatched region lengths
    let mut buf = vec![0u8; 128];
    buf[0..4].copy_from_slice(b"RSHM");
    buf[4..8].copy_from_slice(&1u32.to_le_bytes());
    buf[8..12].copy_from_slice(&1024u32.to_le_bytes());
    buf[12..16].copy_from_slice(&0xffff_ffffu32.to_le_bytes());
    std::fs::write(p, &buf).unwrap();
    match Shm::open(p) {
        Ok(_) => panic!("corrupt header must be rejected"),
        Err(e) => assert_eq!(e.kind(), std::io::ErrorKind::InvalidData),
    }
    let _ = std::fs::remove_file(p);
}

#[test]
fn shm_create_rejects_overflow_and_put_bounds_do_not_panic() {
    let p = "/tmp/bb-regress-overflow.shm";
    let _ = std::fs::remove_file(p);
    assert!(Shm::create(p, usize::MAX, 1).is_err(), "slot_size overflow must return Err");
    assert!(Shm::create(p, 1024, usize::MAX).is_err(), "slot_count overflow must return Err");
    assert!(Shm::create(p, (u32::MAX as usize) + 1, 1).is_err(), "u32 slot_size cap");
    assert!(Shm::create(p, 0, 8).is_err());

    let shm = Shm::create(p, 1024, 2).unwrap();
    assert!(!shm.put(2, b"x"), "out-of-range slot must be rejected");
    assert!(!shm.put(0, &vec![0u8; 1025]), "oversized payload must be rejected");
    assert_eq!(shm.free_count(), 2, "rejected put must not consume a slot");
    let slot = shm.alloc(4).unwrap();
    assert!(shm.put(slot, b"abcd"));
    drop(shm);
    let _ = std::fs::remove_file(p);
}

#[tokio::test]
async fn send_failure_reclaims_local_slots() {
    let path = "/tmp/bb-regress-sendfail.shm";
    let _ = std::fs::remove_file(path);
    let shm = Arc::new(Shm::create(path, 1024, 8).unwrap());
    let (peer, rx) = Peer::new("rust-parent", 16, Some(shm.clone()), 1);
    peer.dispatch(hi_with_m()[4..].to_vec());
    drop(rx); // every subsequent send_frame fails
    let err = peer.call("m", json!(["hello"])).await.unwrap_err();
    assert!(err.message.contains("send failed"), "{err}");
    assert_eq!(shm.free_count(), 8, "local slot leaked on send failure");
    assert_eq!(shm.held_count(None), 0);
    drop(peer);
    let _ = std::fs::remove_file(path);
}

#[test]
fn parse_ack_rejects_inflated_count() {
    let mut body = vec![0u8; 20];
    body[0] = wire::KIND_ACK;
    body[16..20].copy_from_slice(&0xffff_ffffu32.to_le_bytes());
    assert!(wire::parse_ack(&body).is_none(), "inflated ACK count must fail closed");
}

fn dummy_handler() -> bun_bridge::Handler {
    handler(|_: serde_json::Value, _| async move { Ok(bun_bridge::Out::Val(json!(null))) })
}

fn hi_with_m() -> Vec<u8> {
    wire::build_hi(&[wire::SigEntry { name: "m".into(), params: "".into(), ret: "j".into() }]).unwrap()
}

#[tokio::test]
async fn register_after_hi_and_invalid_signatures_fail() {
    let (peer, _rx) = Peer::new("rust-parent", 16, None, 1);
    assert!(peer.register("ok", "sn", "j", dummy_handler()).is_ok());
    assert!(peer.register("", "", "j", dummy_handler()).is_err());
    assert!(peer.register(&"x".repeat(4097), "", "j", dummy_handler()).is_err());
    assert!(peer.register("bad-p", "x", "j", dummy_handler()).is_err());
    assert!(peer.register("bad-r", "", "x", dummy_handler()).is_err());
    peer.start();
    let err = peer.register("late", "", "j", dummy_handler()).unwrap_err();
    assert!(err.message.contains("after HI"), "{err}");
}

#[test]
fn method_order_matches_js_utf16_sort() {
    let entries = vec![
        wire::SigEntry { name: "😀.f".into(), params: "".into(), ret: "j".into() },
        wire::SigEntry { name: "＀.f".into(), params: "".into(), ret: "j".into() },
        wire::SigEntry { name: "A.f".into(), params: "".into(), ret: "j".into() },
    ];
    let (table, _) = methods::build_index(&entries, &[]);
    // JS sort() compares UTF-16 code units: surrogate D83D < FF00, so emoji sorts before U+FF00.
    assert_eq!(table, vec!["A.f", "😀.f", "＀.f"]);
}

#[test]
fn wire_builders_reject_truncation() {
    let too_long = wire::SigEntry { name: "x".repeat(65536), params: "".into(), ret: "j".into() };
    assert!(wire::build_hi(&[too_long]).is_err());
    assert!(wire::build_call(wire::KIND_REQ, 0, 1, &[wire::AT_Z; 256], &[0u8; 2048]).is_err());
    assert!(wire::build_call(wire::KIND_REQ, 0, 1, &[wire::AT_Z], &[0u8; 4]).is_err());
    assert!(wire::build_hi(&[]).is_ok());
}

#[tokio::test]
async fn blob_ref_validates_index_and_quota_immediately() {
    let (peer, mut rx) = Peer::new("rust-parent", 16, None, 1);
    peer.dispatch(hi_with_m()[4..].to_vec());
    let err = peer.call_blob("m", json!([{"bsend": 3}]), vec![b"a".to_vec()]).await.unwrap_err();
    assert!(err.message.contains("out of range"), "{err}");
    let err = peer.call_blob("m", json!([{"bsend": -1}]), vec![]).await.unwrap_err();
    assert!(err.message.contains("blob_ref"), "{err}");
    let err = peer
        .call_blob("m", json!([{"bsend": 0}, {"bsend": 0}]), vec![b"a".to_vec()])
        .await
        .unwrap_err();
    assert!(err.message.contains("once"), "{err}");
    assert!(rx.try_recv().is_err(), "invalid params must not emit a wire frame");
}

#[tokio::test]
async fn blob_quota_exceeded_fails_fast() {
    let path = "/tmp/bb-regress-quota.shm";
    let _ = std::fs::remove_file(path);
    let shm = std::sync::Arc::new(Shm::create(path, 1024, 12).unwrap()); // quota = 5
    let (peer, _rx) = Peer::new("rust-parent", 16, Some(shm), 1);
    peer.dispatch(hi_with_m()[4..].to_vec());
    let params = json!(["a", "b", "c", "d", "e", "f"]);
    let t = Instant::now();
    let err = tokio::time::timeout(
        Duration::from_secs(2),
        peer.call("m", params),
    )
    .await
    .expect("must not wait out the 30s slot_timeout")
    .unwrap_err();
    assert!(t.elapsed() < Duration::from_secs(1));
    assert!(err.message.contains("quota"), "{err}");
    let _ = std::fs::remove_file(path);
}

#[tokio::test]
async fn error_and_none_responses_still_ack_their_slot() {
    let (peer, mut rx) = Peer::new("rust-parent", 16, None, 1);
    peer.dispatch(hi_with_m()[4..].to_vec());
    for rkind in [wire::RT_ERR, wire::RT_NONE] {
        let call = tokio::spawn({
            let p = peer.clone();
            async move { p.call_mi(0, json!([]), Duration::from_secs(2)).await }
        });
        let req = tokio::time::timeout(Duration::from_secs(2), rx.recv()).await.unwrap().unwrap();
        let id = u32::from_le_bytes(req[8..12].try_into().unwrap());
        let res = wire::build_res(id, rkind, 7, 0, b"boom");
        peer.dispatch(res[4..].to_vec());
        let _ = call.await.unwrap();
        let mut slots = Vec::new();
        for _ in 0..40 {
            while let Ok(f) = rx.try_recv() {
                if f[4] == wire::KIND_ACK {
                    slots.extend(wire::parse_ack(&f[4..]).unwrap());
                }
            }
            if !slots.is_empty() { break; }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(slots, vec![7], "rkind={rkind} must ACK its response slot");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn drop_waits_for_graceful_child_exit() {
    let flag = "/tmp/bb-regress-graceful.flag";
    let shm = "/tmp/bb-regress-graceful.shm";
    let _ = std::fs::remove_file(flag);
    let _ = std::fs::remove_file(shm);
    // Invoke the shell directly instead of a fixed shebang script: on Linux a stale
    // process holding the script fd makes exec fail with ETXTBSY ("Text file busy").
    let mut cfg = bun_bridge::BridgeConfig::default();
    cfg.child = "/bin/sh".into();
    cfg.args = vec!["-c".into(), format!("cat >/dev/null; echo exited > {flag}")];
    cfg.shm_path = Some(shm.into());
    cfg.shm_slot = 1024;
    cfg.shm_count = 8;
    let bridge = bun_bridge::Bridge::start_with(cfg).await.unwrap();
    drop(bridge);
    assert!(std::path::Path::new(flag).exists(), "child did not get a clean stdin EOF before kill");
    assert!(std::path::Path::new(shm).exists(), "drop must not unlink a caller-supplied arena");
    let _ = std::fs::remove_file(flag);
    let _ = std::fs::remove_file(shm);
}

#[cfg(unix)]
#[tokio::test]
async fn drop_kills_stubborn_child_after_grace() {
    let shm = "/tmp/bb-regress-stubborn.shm";
    let _ = std::fs::remove_file(shm);
    // No shebang script: a lingering child from an earlier run can hold its fd open and
    // make spawn fail with ETXTBSY on Linux even after the file is rewritten.
    let mut cfg = bun_bridge::BridgeConfig::default();
    cfg.child = "/bin/sh".into();
    cfg.args = vec!["-c".into(), "exec sleep 30".into()];
    cfg.shm_path = Some(shm.into());
    cfg.shm_slot = 1024;
    cfg.shm_count = 8;
    let bridge = bun_bridge::Bridge::start_with(cfg).await.unwrap();
    let t = Instant::now();
    drop(bridge);
    assert!(t.elapsed() >= Duration::from_millis(1500), "left grace period too early: {:?}", t.elapsed());
    assert!(t.elapsed() < Duration::from_secs(5), "kill took too long: {:?}", t.elapsed());
    let _ = std::fs::remove_file(shm);
}

#[cfg(unix)]
#[tokio::test]
async fn shm_failure_does_not_tell_child_to_join() {
    let script = "/tmp/bb-regress-env.sh";
    let out = "/tmp/bb-regress-env.txt";
    let shm = "/tmp/bb-regress-env.shm";
    let _ = std::fs::remove_file(out);
    std::fs::write(
        script,
        format!("#!/bin/sh\nprintf 'JOIN=%s\\n' \"$RPC_SHM_JOIN\" > {out}\ncat >/dev/null\n"),
    )
    .unwrap();
    std::fs::set_permissions(script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut cfg = bun_bridge::BridgeConfig::default();
    cfg.child = script.into();
    cfg.shm_path = Some(shm.into());
    cfg.shm_slot = 0; // forces Shm::create to fail
    cfg.shm_count = 4;
    let bridge = bun_bridge::Bridge::start_with(cfg).await.unwrap();
    drop(bridge);
    let seen = std::fs::read_to_string(out).unwrap();
    assert_eq!(seen.trim(), "JOIN=", "child must not be told to join a nonexistent arena: {seen:?}");
    let _ = std::fs::remove_file(script);
    let _ = std::fs::remove_file(out);
    let _ = std::fs::remove_file(shm);
}

#[tokio::test]
async fn blob_rejects_u64_slot_and_len_without_truncation() {
    let path = "/tmp/bb-regress-blob-u64.shm";
    let _ = std::fs::remove_file(path);
    let shm = Arc::new(Shm::create(path, 1024, 4).unwrap());
    let (peer, _rx) = Peer::new("rust-parent", 16, Some(shm), 1);
    let overflow = u32::MAX as u64 + 1;
    assert!(peer.blob(&json!({"blob": [overflow, 4]})).is_none(), "slot truncation");
    assert!(peer.blob(&json!({"blob": [0, overflow]})).is_none(), "len truncation");
    drop(peer);
    let _ = std::fs::remove_file(path);
}

#[tokio::test]
async fn oversized_response_reports_blob_vs_slot() {
    let path = "/tmp/bb-regress-res-size.shm";
    let _ = std::fs::remove_file(path);
    let shm = Arc::new(Shm::create(path, 1024, 8).unwrap());
    let (server, mut rx) = Peer::new("server", 16, Some(shm), 2);
    server
        .register(
            "big",
            "",
            "s",
            handler(|_: serde_json::Value, _| async move { Ok(Out::Val(json!("x".repeat(2000)))) }),
        )
        .unwrap();
    server.dispatch(hi_with_m()[4..].to_vec()); // union table: ["big", "m"], so mi=0 is "big"
    let req = wire::build_call(wire::KIND_REQ, 0, 1, &[], &[]).unwrap();
    server.dispatch(req[4..].to_vec());
    let res = tokio::time::timeout(Duration::from_secs(2), rx.recv()).await.unwrap().unwrap();
    let r = wire::parse_res(&res[4..]).unwrap();
    assert_eq!(r.rkind, wire::RT_ERR);
    let msg = String::from_utf8_lossy(r.msg);
    assert!(msg.contains("response blob 2000 > slot 1024"), "unexpected error: {msg}");
    drop(server);
    let _ = std::fs::remove_file(path);
}

#[test]
fn reusing_live_shm_arena_is_refused() {
    let path = "/tmp/bb-regress-live-arena.shm";
    let _ = std::fs::remove_file(path);
    let a = Shm::create(path, 1024, 4).unwrap();
    let (slot, _) = a.alloc_write(b"HELLO").unwrap();
    let b = Shm::open(path).unwrap();
    assert_eq!(b.view(slot, 5).unwrap(), b"HELLO");
    let err = Shm::create(path, 1024, 4).err().unwrap();
    assert_eq!(err.kind(), std::io::ErrorKind::ResourceBusy);
    assert!(err.to_string().contains("in use by pid"));
    assert_eq!(b.view(slot, 5).unwrap(), b"HELLO", "live arena must not be truncated");
    drop(a);
    drop(b);
    // After the creator exits, a stale file with its pid may be reused after a crash.
    let _ = std::fs::remove_file(path);
}

#[tokio::test]
async fn call_id_wraps_in_u32_and_stays_matched() {
    let (peer, mut rx) = Peer::new("rust-parent", 16, None, 0xffff_fffe);
    peer.dispatch(hi_with_m()[4..].to_vec());
    for (call_no, expected_id) in [(1, 0xffff_fffeu32), (2, 0)] {
        let call = tokio::spawn({
            let p = peer.clone();
            async move { p.call_mi(0, json!([]), Duration::from_secs(2)).await }
        });
        let req = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        let id = u32::from_le_bytes(req[8..12].try_into().unwrap());
        assert_eq!(id, expected_id, "call {call_no} id must wrap in u32");
        let res = wire::build_res(id, wire::RT_NONE, 0, 0, b"");
        peer.dispatch(res[4..].to_vec());
        assert!(call.await.unwrap().is_ok(), "call {call_no} must match its pending entry");
    }
    assert_eq!(peer.pending_len(), 0);
}

#[tokio::test]
async fn non_finite_number_arg_fails_closed() {
    let (peer, mut rx) = Peer::new("server", 16, None, 2);
    peer.register("m", "n", "j", dummy_handler()).unwrap();
    peer.dispatch(wire::build_hi(&[]).unwrap()[4..].to_vec());
    for nan in [f64::NAN.to_bits(), f64::INFINITY.to_bits(), f64::NEG_INFINITY.to_bits()] {
        let mut vals = vec![0u8; 8];
        vals.copy_from_slice(&nan.to_le_bytes());
        let req = wire::build_call(wire::KIND_REQ, 0, 1, &[wire::AT_N], &vals).unwrap();
        peer.dispatch(req[4..].to_vec());
        let res = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        let r = wire::parse_res(&res[4..]).unwrap();
        assert_eq!(r.rkind, wire::RT_ERR, "non-finite f64 must fail, not become JSON null");
        assert!(String::from_utf8_lossy(r.msg).contains("bad payload"));
    }
}

#[test]
fn alloc_batch_enforces_quota_under_concurrency() {
    let path = "/tmp/bb-regress-batch.shm";
    let _ = std::fs::remove_file(path);
    let shm = Arc::new(Shm::create(path, 64, 8).unwrap());
    let quota = 3;
    let b = vec![1u8; 4];
    std::thread::scope(|scope| {
        let mut handles = Vec::new();
        for _ in 0..8 {
            let shm = shm.clone();
            let b = b.clone();
            handles.push(scope.spawn(move || shm.alloc_batch(&[b], true, quota)));
        }
        let mut ok = 0;
        for h in handles {
            if h.join().unwrap().is_some() {
                ok += 1;
            }
        }
        assert_eq!(ok, quota, "concurrent alloc_batch must never exceed the per-class quota");
    });
    assert_eq!(shm.held_count(Some(true)), quota);
    let resp = shm.alloc_batch(&[b], false, quota).unwrap();
    assert_eq!(resp.len(), 1, "response class has its own quota");
    drop(shm);
    let _ = std::fs::remove_file(path);
}

#[tokio::test]
async fn response_slot_zero_is_acked() {
    let path = "/tmp/bb-regress-slot0.shm";
    let _ = std::fs::remove_file(path);
    let shm = Arc::new(Shm::create(path, 64, 4).unwrap());
    // The peer holds all 4 slots (including slot 0) in its own region and responds with slot 0.
    let peer_shm = Arc::new(Shm::open(path).unwrap());
    let mut slot = u32::MAX;
    for _ in 0..4 {
        let (s, _) = peer_shm.alloc_write(b"data").unwrap();
        slot = s;
    }
    assert_eq!(slot, 0, "last allocation must be slot 0");
    assert_eq!(peer_shm.free_count(), 0);
    let (peer, mut rx) = Peer::new("rust-parent", 8, Some(shm.clone()), 1);
    let res = wire::build_res(1, wire::RT_B, slot, 4, b"");
    peer.dispatch(res[4..].to_vec());

    let ack = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ack[4], wire::KIND_ACK, "slot 0 must produce an ACK, not be treated as no-slot");
    let slots = wire::parse_ack(&ack[4..]).unwrap();
    assert!(slots.contains(&0), "ACK must contain slot 0, got {slots:?}");
    peer_shm.release(0);
    assert_eq!(peer_shm.free_count(), 1, "peer must reclaim slot 0 after ACK");
    drop(peer);
    drop(shm);
    drop(peer_shm);
    let _ = std::fs::remove_file(path);
}

#[tokio::test]
async fn duplicate_hi_fails_closed() {
    let (peer, _rx) = Peer::new("rust-parent", 8, None, 1);
    let hi = wire::build_hi(&[wire::SigEntry {
        name: "m".into(),
        params: "".into(),
        ret: "v".into(),
    }])
    .unwrap();
    peer.dispatch(hi[4..].to_vec());
    assert!(peer.wait_ready().await.is_ok());
    peer.dispatch(hi[4..].to_vec());
    assert!(
        peer.wait_ready().await.unwrap_err().message.contains("channel closed"),
        "a second HI must close the channel instead of re-mapping in-flight mi values"
    );
}

#[tokio::test]
async fn shared_string_and_bytes_slot_is_acked_only_after_handler() {
    let path = "/tmp/bb-regress-shared-slot.shm";
    let _ = std::fs::remove_file(path);
    let shm = Arc::new(Shm::create(path, 64, 4).unwrap());
    let peer_shm = Arc::new(Shm::open(path).unwrap());
    let (slot, _) = peer_shm.alloc_write(b"AB").unwrap();
    let (peer, mut rx) = Peer::new("server", 16, Some(shm.clone()), 2);
    let gate = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let gate2 = gate.clone();
    peer.register(
        "m",
        "sy",
        "v",
        Arc::new(move |_p, _peer| {
            let gate = gate2.clone();
            Box::pin(async move {
                while !gate.load(std::sync::atomic::Ordering::Acquire) {
                    tokio::task::yield_now().await;
                }
                Ok(Out::Val(serde_json::Value::Null))
            })
        }),
    )
    .unwrap();
    peer.dispatch(wire::build_hi(&[]).unwrap()[4..].to_vec());
    let mut vals = vec![0u8; 16];
    vals[0..4].copy_from_slice(&slot.to_le_bytes());
    vals[4..8].copy_from_slice(&2u32.to_le_bytes());
    vals[8..12].copy_from_slice(&slot.to_le_bytes());
    vals[12..16].copy_from_slice(&2u32.to_le_bytes());
    let req = wire::build_call(wire::KIND_REQ, 0, 7, &[wire::AT_S, wire::AT_Y], &vals).unwrap();
    peer.dispatch(req[4..].to_vec());

    // The slot is also referenced by AT.Y, so the handler still holds a view into it.
    let early = tokio::time::timeout(Duration::from_millis(80), rx.recv()).await;
    assert!(early.is_err(), "a shared AT.S/AT.Y slot must not be ACKed before the handler returns");
    gate.store(true, std::sync::atomic::Ordering::Release);

    let mut acked = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < deadline {
        let frame = tokio::time::timeout_at(deadline, rx.recv()).await.unwrap().unwrap();
        if frame[4] == wire::KIND_ACK {
            acked = wire::parse_ack(&frame[4..]).unwrap();
            break;
        }
    }
    assert_eq!(acked, vec![slot], "shared slot must be ACKed once after the handler returns");
    peer_shm.release(slot);
    assert_eq!(peer_shm.free_count(), 4, "peer must reclaim the shared slot after ACK");
    drop(peer);
    drop(shm);
    drop(peer_shm);
    let _ = std::fs::remove_file(path);
}

#[tokio::test]
async fn duplicate_local_registration_and_bad_ret_fail() {
    let (peer, _rx) = Peer::new("rust-parent", 8, None, 1);
    peer.register("m", "", "j", dummy_handler()).unwrap();
    assert!(peer.register("m", "", "s", dummy_handler()).unwrap_err().message.contains("duplicate"));
    assert!(peer.register("empty-ret", "", "", dummy_handler()).is_err());
    assert!(peer.register("long-ret", "", "sv", dummy_handler()).is_err());
}

#[tokio::test]
async fn second_start_fails_closed() {
    let (peer, mut rx) = Peer::new("rust-parent", 8, None, 1);
    peer.start();
    assert_eq!(rx.try_recv().unwrap()[4], wire::KIND_HI);
    peer.start();
    assert!(rx.try_recv().is_err(), "a duplicate local HI must not be put on the wire");
    assert!(peer.wait_ready().await.unwrap_err().message.contains("channel closed"));
}

#[tokio::test]
async fn oversized_union_is_rejected_not_truncated() {
    let (peer, _rx) = Peer::new("rust-parent", 8, None, 1);
    peer.register("local", "", "v", dummy_handler()).unwrap();
    let entries: Vec<wire::SigEntry> = (0..u16::MAX as usize)
        .map(|i| wire::SigEntry { name: format!("m{i:05}"), params: String::new(), ret: "v".into() })
        .collect();
    let hi = wire::build_hi(&entries).unwrap();
    peer.dispatch(hi[4..].to_vec());
    let err = peer.wait_ready().await.unwrap_err();
    assert!(err.message.contains("channel closed"), "{err}");
}

#[cfg(unix)]
#[tokio::test]
async fn handler_panic_returns_error_and_acks_slots() {
    let path = "/tmp/bb-regress-handler-panic.shm";
    let _ = std::fs::remove_file(path);
    let shm = Arc::new(Shm::create(path, 64, 4).unwrap());
    let peer_shm = Arc::new(Shm::open(path).unwrap());
    let (slot, _) = peer_shm.alloc_write(b"x").unwrap();
    let (peer, mut rx) = Peer::new("server", 16, Some(shm.clone()), 2);
    peer.register(
        "m",
        "y",
        "v",
        Arc::new(|_: serde_json::Value, _| -> bun_bridge::rpc::Fut { panic!("boom") }),
    )
    .unwrap();
    peer.dispatch(wire::build_hi(&[]).unwrap()[4..].to_vec());
    let mut vals = vec![0u8; 8];
    vals[0..4].copy_from_slice(&slot.to_le_bytes());
    vals[4..8].copy_from_slice(&1u32.to_le_bytes());
    let req = wire::build_call(wire::KIND_REQ, 0, 7, &[wire::AT_Y], &vals).unwrap();
    peer.dispatch(req[4..].to_vec());

    let mut error = false;
    let mut acked = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < deadline && (!error || acked.is_empty()) {
        let frame = tokio::time::timeout_at(deadline, rx.recv()).await.unwrap().unwrap();
        if frame[4] == wire::KIND_RES {
            let r = wire::parse_res(&frame[4..]).unwrap();
            error = r.rkind == wire::RT_ERR && String::from_utf8_lossy(r.msg).contains("handler panicked");
        } else if frame[4] == wire::KIND_ACK {
            acked = wire::parse_ack(&frame[4..]).unwrap();
        }
    }
    assert!(error, "handler panic must become an RPC error");
    assert_eq!(acked, vec![slot], "panic path must still ACK the request slot");
    peer_shm.release(slot);
    drop(peer);
    drop(shm);
    drop(peer_shm);
    let _ = std::fs::remove_file(path);
}

#[tokio::test]
async fn args_frame_with_trailing_bytes_is_rejected() {
    let (peer, mut rx) = Peer::new("server", 8, None, 2);
    peer.dispatch(wire::build_hi(&[]).unwrap()[4..].to_vec());
    let mut req = wire::build_call(wire::KIND_REQ, 0, 1, &[], &[]).unwrap();
    req.push(0);
    let len = (req.len() - 4) as u32;
    req[..4].copy_from_slice(&len.to_le_bytes());
    peer.dispatch(req[4..].to_vec());
    let res = tokio::time::timeout(Duration::from_secs(2), rx.recv()).await.unwrap().unwrap();
    let r = wire::parse_res(&res[4..]).unwrap();
    assert_eq!(r.rkind, wire::RT_ERR);
    assert!(String::from_utf8_lossy(r.msg).contains("bad payload"));
}

#[cfg(unix)]
#[tokio::test]
async fn setup_panic_does_not_spawn_child() {
    let script = "/tmp/bb-regress-setup-panic.sh";
    let flag = "/tmp/bb-regress-setup-panic.flag";
    let shm = "/tmp/bb-regress-setup-panic.shm";
    let _ = std::fs::remove_file(flag);
    let _ = std::fs::remove_file(shm);
    std::fs::write(script, format!("#!/bin/sh\ntouch {flag}\n")).unwrap();
    std::fs::set_permissions(script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut cfg = bun_bridge::BridgeConfig::default();
    cfg.child = script.into();
    cfg.shm_path = Some(shm.into());
    cfg.shm_slot = 1024;
    cfg.shm_count = 4;
    let err = bun_bridge::Bridge::start_with_setup(cfg, |_| panic!("setup boom"))
        .await
        .err()
        .expect("setup panic must be returned as an error");
    assert!(err.to_string().contains("setup panicked"), "{err}");
    assert!(!std::path::Path::new(flag).exists(), "child must not be spawned before setup succeeds");
    let _ = std::fs::remove_file(script);
    let _ = std::fs::remove_file(shm);
}

#[cfg(unix)]
#[test]
fn shm_open_rejects_non_regular_file() {
    let err = match Shm::open("/dev/null") {
        Ok(_) => panic!("/dev/null must not be accepted as an arena"),
        Err(e) => e,
    };
    assert!(err.to_string().contains("not a regular file"), "{err}");
}

#[tokio::test]
async fn large_negotiated_tables_are_indexed_without_nested_scans() {
    // 32767 x 32767 nested comparisons would stall the reader for seconds; on_hi must build an index.
    const N: usize = 32767;
    let (peer, _rx) = Peer::new("rust-parent", 8, None, 1);
    let h = dummy_handler();
    for i in 0..N {
        peer.register(&format!("l{i:05}"), "", "v", h.clone()).unwrap();
    }
    let entries: Vec<wire::SigEntry> = (0..N)
        .map(|i| wire::SigEntry { name: format!("p{i:05}"), params: String::new(), ret: "v".into() })
        .collect();
    let frame = wire::build_hi(&entries).unwrap();
    let t = Instant::now();
    peer.dispatch(frame[4..].to_vec());
    assert_eq!(peer.method_table().len(), N * 2);
    assert!(t.elapsed() < Duration::from_secs(2), "on_hi took {:?}", t.elapsed());
}

#[tokio::test]
async fn ack_with_trailing_bytes_fails_closed() {
    let (peer, _rx) = Peer::new("rust-parent", 8, None, 1);
    let mut bad = wire::build_ack(&[1]);
    bad.extend_from_slice(&[0; 4]);
    peer.dispatch(bad[4..].to_vec());
    assert!(peer.wait_ready().await.is_err(), "padded ACK must shut down the link");
}

#[tokio::test]
async fn res_with_out_of_range_slot_fails_closed() {
    let path = "/tmp/bb-regress-bad-res.shm";
    let _ = std::fs::remove_file(path);
    let shm = Arc::new(Shm::create(path, 64, 2).unwrap());
    let (peer, _rx) = Peer::new("rust-parent", 8, Some(shm), 1);
    let bad = wire::build_res(1, wire::RT_S, 9999, 0, b"");
    peer.dispatch(bad[4..].to_vec());
    assert!(peer.wait_ready().await.is_err(), "bad RES slot must shut down the link");
    let _ = std::fs::remove_file(path);
}
