use super::*;

#[test]
fn open_request_round_trips() {
    let req = Request::open(24, 80);
    assert_eq!(
        String::from_utf8(req.to_bytes()).unwrap(),
        r#"{"v":1,"op":"open","rows":24,"cols":80}"#
    );
    assert_eq!(Request::parse(&req.to_bytes()), Some(req));
}

#[test]
fn request_rejects_unknown_op_extra_fields_and_bad_sizes() {
    for bad in [
        r#"{"v":1,"op":"spawn","rows":24,"cols":80}"#,
        r#"{"v":1,"op":"open","rows":24,"cols":80,"path":"/dev/pts/0"}"#,
        r#"{"v":2,"op":"open","rows":24,"cols":80}"#,
        r#"{"v":1,"op":"open","rows":0,"cols":80}"#,
        r#"{"v":1,"op":"open","rows":24,"cols":0}"#,
        r#"{"v":1,"op":"open","rows":70000,"cols":80}"#,
        r#"{"v":1,"op":"open","rows":24}"#,
        "not json",
        "",
    ] {
        assert_eq!(Request::parse(bad.as_bytes()), None, "{bad}");
    }
}

#[test]
fn replies_round_trip_in_spec_shape() {
    let ok = Reply::Opened {
        pts: "/dev/pts/7".into(),
    };
    assert_eq!(
        String::from_utf8(ok.to_bytes()).unwrap(),
        r#"{"v":1,"ok":true,"pts":"/dev/pts/7"}"#
    );
    assert_eq!(Reply::parse(&ok.to_bytes()).unwrap(), ok);

    for (code, text) in [
        (ErrorCode::Limit, "limit"),
        (ErrorCode::BadRequest, "bad_request"),
        (ErrorCode::Io, "io"),
    ] {
        let r = Reply::Refused(code);
        assert_eq!(
            String::from_utf8(r.to_bytes()).unwrap(),
            format!(r#"{{"v":1,"ok":false,"error":"{text}"}}"#)
        );
        assert_eq!(Reply::parse(&r.to_bytes()).unwrap(), r);
        assert_eq!(code.to_string(), text);
    }
}

#[test]
fn reply_rejects_inconsistent_shapes() {
    for bad in [
        r#"{"v":1,"ok":true}"#,
        r#"{"v":1,"ok":false}"#,
        r#"{"v":1,"ok":true,"pts":"/dev/pts/1","error":"io"}"#,
        r#"{"v":2,"ok":true,"pts":"/dev/pts/1"}"#,
        r#"{"v":1,"ok":false,"error":"nope"}"#,
    ] {
        assert!(Reply::parse(bad.as_bytes()).is_err(), "{bad}");
    }
}
