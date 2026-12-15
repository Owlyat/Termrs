//! Consolidated unit tests for the `termrs-share-proto` crate.
//! Generated from the per-module test files; each nested module keeps
//! the imports of the module it used to sit beside.

mod crate_tests {

    #![allow(unused_imports)]
    use crate::*;
    use std::fmt;

        fn roundtrip(frame: Frame) {
            let bytes = frame.encode();
            let body = body_len(bytes[..LEN_PREFIX].try_into().unwrap()).unwrap();
            assert_eq!(body, bytes.len() - LEN_PREFIX);
            let tag = bytes[LEN_PREFIX];
            let payload = &bytes[LEN_PREFIX + 1..];
            assert_eq!(Frame::decode(tag, payload).unwrap(), frame);
        }

        #[test]
        fn all_frames_roundtrip() {
            roundtrip(Frame::Hello(Hello {
                mode: Mode::Control,
                cols: 120,
                rows: 40,
                code: "AB12CD".into(),
            }));
            roundtrip(Frame::Hello(Hello {
                mode: Mode::ReadOnly,
                cols: 80,
                rows: 24,
                code: String::new(),
            }));
            roundtrip(Frame::Snapshot(b"\x1b[2Jhello".to_vec()));
            roundtrip(Frame::Output(b"world\r\n".to_vec()));
            roundtrip(Frame::Input(vec![0x03]));
            roundtrip(Frame::Input(Vec::new()));
            roundtrip(Frame::Resize {
                cols: 100,
                rows: 30,
            });
            roundtrip(Frame::Error("nope".into()));
        }

        #[test]
        fn length_prefix_guards() {
            assert_eq!(body_len([0, 0, 0, 0]), Err(ProtoError::Short));
            assert_eq!(
                body_len(((MAX_BODY + 1) as u32).to_be_bytes()),
                Err(ProtoError::TooLarge(MAX_BODY + 1))
            );
            assert_eq!(
                body_len(5u32.to_be_bytes()).unwrap(),
                5
            );
        }

        #[test]
        fn snapshot_size_roundtrips() {
            let payload = encode_snapshot(120, 40, b"\x1b[2Jhi");
            assert_eq!(
                decode_snapshot(&payload).unwrap(),
                (120, 40, &b"\x1b[2Jhi"[..])
            );
            assert_eq!(decode_snapshot(b"\x00\x01"), Err(ProtoError::Short));
            assert_eq!(decode_snapshot(b""), Err(ProtoError::Short));
        }

        #[test]
        fn bad_frames_rejected() {
            assert_eq!(Frame::decode(99, b"x"), Err(ProtoError::UnknownTag(99)));
            assert_eq!(Frame::decode(tag::RESIZE, b"\x00"), Err(ProtoError::Short));
            let mut hello = Vec::new();
            Hello {
                mode: Mode::Control,
                cols: 1,
                rows: 1,
                code: "x".into(),
            }
            .encode_into(&mut hello);
            hello[0] = 9; // bad version
            assert_eq!(
                Frame::decode(tag::HELLO, &hello),
                Err(ProtoError::BadVersion(9))
            );
            hello[0] = PROTOCOL_VERSION;
            hello[1] = 7; // bad mode
            assert_eq!(Frame::decode(tag::HELLO, &hello), Err(ProtoError::BadMode(7)));
        }
}

