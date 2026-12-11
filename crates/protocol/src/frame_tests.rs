//! 帧格式(LE32 长度 + 帧体)的属性/回归:往返、任意切块、半帧保留与上限。
//!
//! 失败时打印输入,方便收缩到最短反例;伪随机数是确定性的,失败可复现。

use std::io::Cursor;

use super::*;

/// 确定性伪随机数,失败可复现。
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0 >> 33
    }

    fn below(&mut self, bound: usize) -> usize {
        (self.next() % bound as u64) as usize
    }

    fn bytes(&mut self, max: usize) -> Vec<u8> {
        let len = self.below(max + 1);
        (0..len).map(|_| self.next() as u8).collect()
    }
}

/// 手工拼一条帧:头按声明长度写,体原样给。
fn frame(body: &[u8]) -> Vec<u8> {
    let mut out = (body.len() as u32).to_le_bytes().to_vec();
    out.extend_from_slice(body);
    out
}

fn header(len: u32) -> [u8; 4] {
    len.to_le_bytes()
}

#[test]
fn encode_writes_a_length_prefixed_body() {
    let reply = Reply {
        preedit: "ni".into(),
        candidates: vec!["你".into(), "尼".into()],
        page: 0,
        page_size: 9,
        ..Reply::default()
    };
    let encoded = encode(&reply).expect("编码应成功");
    let declared = u32::from_le_bytes(encoded[..4].try_into().unwrap()) as usize;
    assert_eq!(declared, encoded.len() - 4, "头里的长度是帧体长度");
    assert!(encoded.len() > 4, "有候选的应答不会只有头");

    let decoded: Reply = decode(&encoded[4..]).expect("解码应成功");
    assert_eq!(decoded.preedit, "ni");
    assert_eq!(decoded.candidates, vec!["你".to_string(), "尼".to_string()]);
    assert_eq!(encode(&decoded).unwrap(), encoded, "编码是规范的");
}

#[test]
fn every_prefix_of_a_frame_is_preserved_until_it_is_complete() {
    let body = b"postcard-like body \x00\xff with punctuation";
    let full = frame(body);
    for cut in 0..full.len() {
        let mut pending = full[..cut].to_vec();
        let before = pending.clone();
        assert_eq!(take_frame(&mut pending), Ok(None), "截断在 {cut} 不该出帧");
        assert_eq!(pending, before, "半帧必须原样留在缓冲里({cut})");
        pending.extend_from_slice(&full[cut..]);
        assert_eq!(
            take_frame(&mut pending),
            Ok(Some(body.to_vec())),
            "补齐后应给出帧体({cut})"
        );
        assert!(pending.is_empty(), "整帧取走后不该留下残渣({cut})");
    }
}

#[test]
fn arbitrary_chunk_boundaries_reassemble_every_frame_in_order() {
    let mut rng = Rng::new(0x5eed);
    for case in 0..64 {
        let bodies: Vec<Vec<u8>> = (0..1 + rng.below(4)).map(|_| rng.bytes(48)).collect();
        let mut stream = Vec::new();
        for body in &bodies {
            stream.extend_from_slice(&frame(body));
        }
        let mut pending = Vec::new();
        let mut got = Vec::new();
        let mut at = 0;
        while at < stream.len() {
            let chunk = 1 + rng.below(7);
            let end = (at + chunk).min(stream.len());
            pending.extend_from_slice(&stream[at..end]);
            at = end;
            while let Some(body) = take_frame(&mut pending).expect("长度合法") {
                got.push(body);
            }
        }
        assert_eq!(got, bodies, "第 {case} 组:切块不能改变帧序与帧体");
        assert!(pending.is_empty(), "第 {case} 组:流读完了缓冲也该空了");
    }
}

#[test]
fn several_frames_in_one_buffer_come_out_in_order() {
    let mut pending = Vec::new();
    for body in [&b""[..], b"a", b"bc"] {
        pending.extend_from_slice(&frame(body));
    }
    assert_eq!(take_frame(&mut pending), Ok(Some(Vec::new())));
    assert_eq!(take_frame(&mut pending), Ok(Some(b"a".to_vec())));
    assert_eq!(take_frame(&mut pending), Ok(Some(b"bc".to_vec())));
    assert_eq!(take_frame(&mut pending), Ok(None));
    assert!(pending.is_empty());
}

#[test]
fn a_header_over_the_limit_is_rejected_without_consuming_it() {
    for len in [MAX_FRAME as u32 + 1, u32::MAX] {
        let mut pending = header(len).to_vec();
        pending.extend_from_slice(b"tail");
        let before = pending.clone();
        assert_eq!(
            take_frame(&mut pending),
            Err(CodecError::TooLarge(len as usize))
        );
        assert_eq!(pending, before, "坏头留在缓冲里,调用方据此断线");
    }
    // 恰好等于上限是合法的,只是帧还没收齐。
    let mut pending = header(MAX_FRAME as u32).to_vec();
    assert_eq!(take_frame(&mut pending), Ok(None));
}

#[test]
fn the_limit_is_inclusive_for_a_complete_frame() {
    let mut pending = frame(&vec![7u8; MAX_FRAME]);
    let body = take_frame(&mut pending).expect("上限内合法").expect("整帧");
    assert_eq!(body.len(), MAX_FRAME);
    assert!(pending.is_empty());
}

#[test]
fn read_frame_matches_take_frame_and_reports_truncation() {
    let mut rng = Rng::new(0xb0b);
    for case in 0..32 {
        let body = rng.bytes(64);
        let bytes = frame(&body);
        let mut pending = bytes.clone();
        let buffered = take_frame(&mut pending).expect("长度合法").expect("整帧");
        let mut cursor = Cursor::new(bytes.clone());
        assert_eq!(read_frame(&mut cursor).expect("读整帧"), buffered);
        assert_eq!(buffered, body, "第 {case} 组往返");

        for cut in 0..bytes.len() {
            let mut cursor = Cursor::new(bytes[..cut].to_vec());
            assert_eq!(
                read_frame(&mut cursor),
                Err(CodecError::Truncated),
                "第 {case} 组:截断在 {cut} 要报 Truncated"
            );
        }
    }
}

#[test]
fn read_frame_rejects_an_oversized_header() {
    let mut cursor = Cursor::new(header(MAX_FRAME as u32 + 1).to_vec());
    assert_eq!(
        read_frame(&mut cursor),
        Err(CodecError::TooLarge(MAX_FRAME + 1))
    );
    let mut cursor = Cursor::new(Vec::new());
    assert_eq!(read_frame(&mut cursor), Err(CodecError::Truncated));
}

#[test]
fn encode_and_decode_round_trip_requests_and_replies() {
    for key in [
        KeyMsg::Letter('A'),
        KeyMsg::Digit(3),
        KeyMsg::Punct('\''),
        KeyMsg::Tab,
    ] {
        let encoded = encode(&Request::Key { session: 9, key }).expect("编码应成功");
        let mut pending = encoded;
        let body = take_frame(&mut pending).expect("长度合法").expect("整帧");
        match decode::<Request>(&body).expect("解码应成功") {
            Request::Key { session, key: got } => {
                assert_eq!(session, 9);
                assert_eq!(got, key);
            }
            other => panic!("解出了别的请求: {other:?}"),
        }
    }
    let reply = Reply {
        commits: vec!["你好".into()],
        chinese: true,
        page_size: 9,
        ..Reply::default()
    };
    let body = frame_body(&reply);
    let decoded: Reply = decode(&body).expect("解码应成功");
    assert_eq!(decoded.commits, vec!["你好".to_string()]);
    assert!(decoded.chinese);
    assert_eq!(decoded.page_size, 9);
}

/// 编码后用同一条缓冲读路径取帧体:把「编」和「收」接在一起测。
fn frame_body<T: Serialize>(value: &T) -> Vec<u8> {
    let mut pending = encode(value).expect("编码应成功");
    take_frame(&mut pending).expect("长度合法").expect("整帧")
}

#[test]
fn zero_length_bodies_survive_both_read_paths() {
    let bytes = header(0).to_vec();
    let mut cursor = Cursor::new(bytes.clone());
    assert_eq!(read_frame(&mut cursor), Ok(Vec::new()));
    let mut pending = bytes;
    assert_eq!(take_frame(&mut pending), Ok(Some(Vec::new())));
    assert!(pending.is_empty());
}
