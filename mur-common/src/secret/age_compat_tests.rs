//! Ciphertext written by `age` 0.11.3 must still decrypt after the 0.13
//! upgrade: users have `.age` secret files and an `age/identity.txt` on disk
//! that were produced by the old crate. The key below is a throwaway generated
//! only for this fixture; it protects nothing.

use super::*;
use secrecy::ExposeSecret;

const FIXTURE_IDENTITY: &str =
    "AGE-SECRET-KEY-12GCTMTRTF7PSDVTWZVAR5MMXGHTX77TNH4TLCSFAT86JA32ZHSAQEP2QGY";
const FIXTURE_PLAINTEXT: &str = "written-by-age-0.11";
const FIXTURE_CIPHERTEXT_HEX: &str = "6167652d656e6372797074696f6e2e6f72672f76310a2d3e20583235353139204861385471506a79716245447a68634b393947745236576f576971714a6f656a7739614161794f625752450a36596834545a6838435032532f475547304e662f72485a7a734d7545304c5534337832665730664649556f0a2d3e2076435e2c2d677265617365203c520a54635741702b66335762494432316a664a42316a6b6c65527350617070506557675a33617a4e6972777941772f47335638510a2d2d2d204c6c6c662b756b4d333362634b6f3547496f4d5879517358637a504176617a394b306e6d326c78437351670ad31900fee6f298e2bce8b8cb60042b4e7a94d5b2b20b2cb3282390f82f6f8deab55a0505c4456dee88f5da6e5db085603848ea";

#[tokio::test]
async fn decrypts_ciphertext_written_by_age_0_11() {
    let dir = tempfile::tempdir().unwrap();
    let id_path = dir.path().join("identity.txt");
    std::fs::write(&id_path, FIXTURE_IDENTITY).unwrap();
    let enc_path = dir.path().join("k.age");
    std::fs::write(&enc_path, hex::decode(FIXTURE_CIPHERTEXT_HEX).unwrap()).unwrap();
    #[cfg(unix)]
    for p in [&id_path, &enc_path] {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    let _env = crate::test_env::EnvGuard::set([("MUR_AGE_IDENTITY_PATH", &id_path)]);
    let v = SecretRef::File(enc_path).resolve().await.unwrap();
    assert_eq!(v.expose_secret(), FIXTURE_PLAINTEXT);
}
