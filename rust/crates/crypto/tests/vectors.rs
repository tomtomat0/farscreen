//! The vectors of `test/airplay/vectors.test.ts` and `test/raop/raop.test.ts` for this crate, and
//! a comparison with the TypeScript version on random inputs.

use aws_lc_rs::digest::{SHA256, digest};
use aws_lc_rs::rsa::{KeySize, OAEP_SHA1_MGF1SHA1, OaepPrivateDecryptingKey, PrivateDecryptingKey};
use farscreen_crypto::aes::{AesCbc, AesCtr};
use farscreen_crypto::chacha::{
    HapCipher, counter_nonce, hkdf, named_nonce, open, seal, seal_in_place,
};
use farscreen_crypto::curves::{
    ed25519_public_key, ed25519_sign, ed25519_verify, x25519, x25519_public_key,
};
use farscreen_crypto::digest::{Challenge, Credentials};
use farscreen_crypto::hash::{sha1, sha512};
use farscreen_crypto::legacy::{setup_seal, verify_seal};
use farscreen_crypto::raop::{AudioCipher, RsaKey, auth_setup_body};
use farscreen_crypto::srp::{SrpClient, SrpResult, Variant};
use farscreen_crypto::{CryptoError, same_bytes, system_random};
use num_bigint::BigUint;

const SEED: &str = "2cc3ae1dd308700548797fd3670b8cb1b4ae1d2f2abcb370db3d0658ee7bf37e";
const SECRET_A: &str = "cddb393ba248bf17d41637104bc49a0282fd9440dd0f378cf64e2166cf539ecb";
const SECRET_B: &str = "30ecabc715082e700f645ff6e69981037970929e9c3b3be2aa9e8152bb3c7a11";
const PUBLIC_A: &str = "5799b2d1efbf86fa9bf48766a17f71d013c31811f952009d4520e51665a5ef7d";
const PUBLIC_B: &str = "4bbad188d8607b99b5a8eef52efd79d4a36582bc339cb3e50ea2ee7541e9996f";
const PAIR_KEY: &str = "406645761b8ff21b659b561b7d7cbee913f844749b447104226d80ad77129344";
const CONTROL_KEY: &str = "3aac43e1e5157af4fb3868cf049a2f5c9d45e911d56bc6bbdfc98c285166454f";
const SUNSCREEN: &[u8] = b"Ladies and Gentlemen of the class of '99: If I could offer you only \
    one tip for the future, sunscreen would be it.";

/// `-` is nothing.
fn unhex(text: &str) -> Vec<u8> {
    if text == "-" {
        return Vec::new();
    }
    assert!(text.len().is_multiple_of(2));
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
        .collect()
}

fn hx<const N: usize>(text: &str) -> [u8; N] {
    unhex(text).try_into().unwrap()
}

fn hex(bytes: impl AsRef<[u8]>) -> String {
    let bytes = bytes.as_ref().iter();
    bytes.map(|byte| format!("{byte:02x}")).collect()
}

fn sha256(bytes: &[u8]) -> String {
    hex(digest(&SHA256, bytes))
}

fn random(length: usize) -> Vec<u8> {
    let mut bytes = vec![0; length];
    system_random(&mut bytes);
    bytes
}

/// The receiver's public value `B = k v + g^b`, computed here without the code under test.
fn server_key(variant: Variant, user: &str, password: &str, salt: &[u8], secret: &[u8]) -> Vec<u8> {
    let (prime, generator) = match variant {
        Variant::HomeKit => (include_str!("data/prime-3072.txt"), 5_u8),
        Variant::Legacy => (include_str!("data/prime-2048.txt"), 2),
    };
    let prime = unhex(&prime.split_whitespace().collect::<String>());
    let hash = |parts: &[&[u8]]| match variant {
        Variant::HomeKit => sha512(parts).to_vec(),
        Variant::Legacy => sha1(parts).to_vec(),
    };
    let padded = |number: &BigUint| {
        let bytes = number.to_bytes_be();
        [vec![0; prime.len() - bytes.len()], bytes].concat()
    };
    let n = BigUint::from_bytes_be(&prime);
    let g = BigUint::from(generator);
    let k = BigUint::from_bytes_be(&hash(&[&prime, &padded(&g)]));
    let login = hash(&[format!("{user}:{password}").as_bytes()]);
    let x = BigUint::from_bytes_be(&hash(&[salt, &login]));
    let b = BigUint::from_bytes_be(secret);
    padded(&((k * g.modpow(&x, &n) + g.modpow(&b, &n)) % &n))
}

#[test]
fn srp_of_homekit() {
    let salt = unhex("c6d36e8654715ad819c88eef350f96f7");
    let a = hx("8ddc5d425952181b5845de2d1c048a2271fbe54fbe0acf87a474f9731b674f00");
    let b = unhex("e4afd3e135a26a56d37fb4003fef3375ac6bb19d3441f3d46288bbbf1cf37b70");
    let client = SrpClient::with_private_key(Variant::HomeKit, "Pair-Setup", "3939", &a);
    assert_eq!(client.public_key().len(), 384);
    assert_eq!(
        hex(&client.public_key()[..16]),
        "981e3154227eba0766abdffd2009bd22"
    );
    assert_eq!(
        sha256(client.public_key()),
        "96afdcd25080693999ee92b00a0a3d6a8c59a3c8b760adc70a79c43c6b84a149"
    );
    let server = server_key(Variant::HomeKit, "Pair-Setup", "3939", &salt, &b);
    assert_eq!(hex(&server[..16]), "f900c0e7847189f3017e295f04240bbe");
    assert_eq!(
        sha256(&server),
        "6871fba024685535e3195efbe618f55803cc703d52acf0f89484d46f12abb745"
    );
    let result = client.finish(&salt, &server).unwrap();
    assert_eq!(hex(result.session_key), HOMEKIT_K);
    assert_eq!(
        hex(result.proof),
        "15d37e81af2db402ccb5a8a118d4d2ff9d4c091deda1acce18b244783b5261c4\
         baf3937c5a812d6f72bb97536d3a327e785234afb6e8bd7f6acf50af14073e2d"
    );
    assert_eq!(
        hex(result.expected_proof),
        "2fea270fd4708233a0462609cea6e3951056e254100a0b560ed16c1c4ae669b3\
         41510d1543272994648a9b706efa64e904719d9ab914a1ed0c79a2029e02c4d9"
    );
}

const HOMEKIT_K: &str = "901efd94f7688d017de8eaecb39fd912fe444af604a97cf39ee42f33c9c64990\
                         aa94c30fd83f3316e40d1c6fca8e39c6e9f617cf9ec45f150dd0760f51444cba";

#[test]
fn hkdf_key_table() {
    let rows = [
        ("Control-Salt", "Control-Write-Encryption-Key", CONTROL_KEY),
        (
            "Control-Salt",
            "Control-Read-Encryption-Key",
            "072c2f9e6effe6117b1a2477b853ec28fc918e426b21e91665bda2075fc0dc96",
        ),
        (
            "Events-Salt",
            "Events-Write-Encryption-Key",
            "2954f98dbc477a24be5c7d09ff8a1c427a96faa556653e0329bc90513a9f6913",
        ),
        (
            "Events-Salt",
            "Events-Read-Encryption-Key",
            "4712e4b627e789ec586344df12559939de7e7c12fae43b266e0d7edd6aee2337",
        ),
        (
            "Pair-Setup-Encrypt-Salt",
            "Pair-Setup-Encrypt-Info",
            PAIR_KEY,
        ),
        (
            "Pair-Setup-Controller-Sign-Salt",
            "Pair-Setup-Controller-Sign-Info",
            "4f7724b99fd04faa80c6267795d026ceaf2492de275aefdd2424f1d781cec444",
        ),
        (
            "Pair-Setup-Accessory-Sign-Salt",
            "Pair-Setup-Accessory-Sign-Info",
            "3c07be2ad79755d5d41d219c25a9c634ba44c6bb0a11b9d3ab0a1941c12ccaa5",
        ),
    ];
    let secret = unhex(HOMEKIT_K);
    for (salt, info, want) in rows {
        assert_eq!(hex(hkdf(&secret, salt, info).unwrap()), want, "{info}");
    }
}

#[test]
fn frames_of_an_encrypted_connection() {
    let key = hx(CONTROL_KEY);
    let plain = b"GET /info RTSP/1.0\r\nCSeq: 0\r\n\r\n";
    let mut cipher = HapCipher::new(key, key);
    let first = cipher.encrypt(plain).unwrap();
    let second = cipher.encrypt(plain).unwrap();
    assert_eq!(
        hex(&first),
        "1f006944a689cd19c54aca4be5dbb0593865a178a4086bbad444aaca288510a2\
         44729c1b3c65adec8efdba601af1815f6b"
    );
    assert_eq!(
        hex(&second),
        "1f008850bd59fbb8d4bded543dd579e7bdba0fd232fe20138475714b50ef1021\
         65f87ee7945b4ee8ea57bbcd2fc098f123"
    );
    // Split anywhere, also down to single bytes.
    let both = [first, second].concat();
    for sizes in [vec![5, 45, 48], vec![1; 98], vec![98]] {
        let mut reader = HapCipher::new(key, key);
        let (mut out, mut rest) = (Vec::new(), &both[..]);
        for size in sizes {
            let (part, next) = rest.split_at(size);
            out.extend(reader.decrypt(part).unwrap());
            rest = next;
        }
        assert!(rest.is_empty());
        assert_eq!(out, plain.repeat(2));
    }

    let long = random(3000);
    let framed = HapCipher::new(key, key).encrypt(&long).unwrap();
    assert_eq!(framed.len(), 3000 + 3 * 18);
    assert_eq!(HapCipher::new(key, key).decrypt(&framed).unwrap(), long);
}

#[test]
fn damaged_frames_are_refused() {
    let key = hx(CONTROL_KEY);
    let good = HapCipher::new(key, key).encrypt(b"hello").unwrap();
    for at in 0..good.len() {
        let mut bad = good.clone();
        bad[at] ^= 1;
        let result = HapCipher::new(key, key).decrypt(&bad);
        // A longer length only means that bytes are missing.
        let waits = at == 1 || (at == 0 && bad[0] > good[0]);
        let want = if waits {
            Ok(Vec::new())
        } else {
            Err(CryptoError::Authentication)
        };
        assert_eq!(result, want, "byte {at}");
    }
    let refused = Err(CryptoError::Authentication);
    assert_eq!(HapCipher::new(key, key).decrypt(&[0, 0]), refused);
    // A frame that came before is not accepted again.
    let mut reader = HapCipher::new(key, key);
    assert_eq!(reader.decrypt(&good).unwrap(), b"hello");
    assert_eq!(reader.decrypt(&good), refused);
    let too_much = vec![1; 2 * 1024 * 1024 + 1];
    assert_eq!(HapCipher::new(key, key).decrypt(&too_much), refused);
}

#[test]
fn chacha20_poly1305() {
    let key = hx(PAIR_KEY);
    let nonce = named_nonce(b"PS-Msg05");
    let sealed = "73c5d192e1af318c14ef51d8c12d716d654a4021d1";
    let plain = unhex("0103616263");
    assert_eq!(hex(seal(&key, nonce, &plain, b"").unwrap()), sealed);
    let mut sealed = unhex(sealed);
    assert_eq!(open(&key, nonce, &sealed, b"").unwrap(), plain);
    let refused = Err(CryptoError::Authentication);
    assert_eq!(open(&key, nonce, &sealed, b"x"), refused);
    sealed[20] ^= 1;
    assert_eq!(open(&key, nonce, &sealed, b""), refused);
    assert_eq!(open(&key, nonce, &sealed[..15], b""), refused);
    assert_eq!(hex(counter_nonce(0x0102)), "000000000201000000000000");

    // RFC 8439, 2.8.2.
    let key = hx("808182838485868788898a8b8c8d8e8f909192939495969798999a9b9c9d9e9f");
    let nonce = hx("070000004041424344454647");
    let aad = unhex("50515253c0c1c2c3c4c5c6c7");
    let boxed = seal(&key, nonce, SUNSCREEN, &aad).unwrap();
    assert_eq!(hex(&boxed[..16]), "d31a8d34648e60db7b86afbc53ef7ec2");
    let (encrypted, tag) = boxed.split_at(SUNSCREEN.len());
    assert_eq!(hex(tag), "1ae10b594f09e26a7e902ecbd0600691");
    assert_eq!(open(&key, nonce, &boxed, &aad).unwrap(), SUNSCREEN);
    let mut data = SUNSCREEN.to_vec();
    let tag = seal_in_place(&key, nonce, &mut data, &aad).unwrap();
    assert_eq!((&data[..], &tag[..]), (encrypted, &boxed[114..]));

    // RFC 8439, 2.4.2: the bare key stream from block 1, which is what the sealed bytes use.
    let key = hx("000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f");
    let boxed = seal(&key, hx("000000000000004a00000000"), SUNSCREEN, b"").unwrap();
    assert_eq!(hex(&boxed[..16]), "6e2e359a2568f98041ba0728dd0d6981");
}

#[test]
fn ed25519_and_x25519() {
    let seed = hx(SEED);
    let public = ed25519_public_key(&seed).unwrap();
    assert_eq!(
        hex(public),
        "f36cd56deed2c796de8231050bd23224462f2d1724cf7aa54d0de75f7cc06f0e"
    );
    let signature = ed25519_sign(&seed, b"farscreen").unwrap();
    assert_eq!(
        hex(signature),
        "a83ac554a4e5d9f20ed50851e62fbe91bcfb7e1208d4df0d834f56b1ba3fbfd1\
         eaa56370efcd5eeb3deb5e09a16299a0da41df42e86bef008ba9bf655c47b00d"
    );
    assert!(ed25519_verify(&public, b"farscreen", &signature));
    assert!(!ed25519_verify(&public, b"farscreeN", &signature));
    assert!(!ed25519_verify(&public[1..], b"farscreen", &signature));
    assert!(!ed25519_verify(&public, b"farscreen", &signature[1..]));

    let (a, b) = (hx(SECRET_A), hx(SECRET_B));
    assert_eq!(hex(x25519_public_key(&a).unwrap()), PUBLIC_A);
    assert_eq!(hex(x25519_public_key(&b).unwrap()), PUBLIC_B);
    let shared = x25519(&a, &unhex(PUBLIC_B)).unwrap();
    assert_eq!(
        hex(shared),
        "53936ea528a383dc87b661969bb15bd3e0d81b87434d9bf5a04ca4e80dd0041d"
    );
    assert_eq!(x25519(&b, &unhex(PUBLIC_A)).unwrap(), shared);
    assert_eq!(
        hex(hkdf(
            &shared,
            "Pair-Verify-Encrypt-Salt",
            "Pair-Verify-Encrypt-Info"
        )
        .unwrap()),
        "bf280d593cc27853b71016eee293293a2099282385d199808eb6b47c05d04de2"
    );
    assert_eq!(x25519(&a, &[9; 31]), Err(CryptoError::PublicKey));
    // A key of small order makes the secret zero. node:crypto refuses it too.
    assert_eq!(x25519(&a, &[0; 32]), Err(CryptoError::PublicKey));
}

#[test]
fn legacy_pairing() {
    let salt = unhex("d6ea30e0fe083599e3d44d125849750e");
    let a = hx("23c21716b373c9068257272b2f281ee82bf4d0f7bb7f078b6f6d031462f4ed3d");
    let b = unhex("1050320d365c165e130cdf05c5064b3b75e313b15825de69a79b03ee49d5009a");
    let user = "A1B2C3D4E5F60718";
    let client = SrpClient::with_private_key(Variant::Legacy, user, "1234", &a);
    assert_eq!(
        sha256(client.public_key()),
        "5f42926780899f4b469df71f0ccd9622b50ab8235ae639d880762564018a03a7"
    );
    let server = server_key(Variant::Legacy, user, "1234", &salt, &b);
    assert_eq!(
        sha256(&server),
        "70b8f1149c258d05bb64f8155c6254e2d4fede625074c1e237300b6845cbac1f"
    );
    let SrpResult {
        session_key,
        proof,
        expected_proof,
    } = client.finish(&salt, &server).unwrap();
    assert_eq!(
        hex(&session_key),
        "fc6faecc67c9d12c6f8534de81b5b14734e9a5af335ee9cb0c0f447b5918afb7a088fd33e9ce6f41"
    );
    assert_eq!(hex(proof), "f60013d04967f4849764ca173b6488705ec93f08");
    assert_eq!(
        hex(expected_proof),
        "707062e16cd2346fe2270c6706968a43ce0c6cf9"
    );

    let seed = hx(SEED);
    let sealed = setup_seal(&session_key, &ed25519_public_key(&seed).unwrap()).unwrap();
    assert_eq!(
        hex(sealed.encrypted),
        "8b0ec2b199342449009a07d15cea84dd56f40c48da1d925f562075180d4c8036"
    );
    assert_eq!(hex(sealed.tag), "bc7e88c7979f987d59dc153fa9c01b33");

    let signed = unhex(&[PUBLIC_A, PUBLIC_B].concat());
    assert_eq!(
        hex(ed25519_sign(&seed, &signed).unwrap()),
        "ea391576ffe0b787fc74ead9e8b6dd1b6b76eb5295c15982f24a934a779da2bc\
         35e3c9d5fec2f623e3df3af5c8c9fb3bb471988f0194e7c813282d38e0fdee0d"
    );
    let data = unhex(
        "38fba6918686c252484f7b75739f01f875193faeb8139a17f3bd6697fc3dfe80\
         8e888f8071b2e9e8cead22782b35ff0bb4fc490efc8b94746aaf183040a06a27",
    );
    assert_eq!(
        hex(verify_seal(&seed, &hx(SECRET_A), &hx(PUBLIC_B), &data).unwrap()),
        "2668c3b4734f41801a020751522b559ce60df19d00eb7cfe8fe955ec029155cb\
         9a0d78a6a221aa9616a1397d62130e3fbc350b552cab8258f48ce12a0042f6c2"
    );
}

#[test]
fn srp_refuses_bad_public_keys() {
    for (variant, prime) in [
        (Variant::HomeKit, include_str!("data/prime-3072.txt")),
        (Variant::Legacy, include_str!("data/prime-2048.txt")),
    ] {
        let prime = unhex(&prime.split_whitespace().collect::<String>());
        let client = SrpClient::new(variant, "Pair-Setup", "1111", system_random).unwrap();
        assert_ne!(client.public_key()[0], 0);
        let one = [vec![0; prime.len() - 1], vec![1]].concat();
        assert!(client.finish(&random(16), &one).is_ok());
        for bad in [
            vec![0; prime.len()],
            prime.clone(),
            vec![1; prime.len() + 1],
            vec![],
        ] {
            let result = client.finish(&random(16), &bad);
            assert!(matches!(result, Err(CryptoError::PublicKey)));
        }
    }
}

#[test]
fn srp_gives_up_on_numbers_that_are_not_random() {
    // With zero as the private value A is 1, so it always has zeros in front.
    let client = SrpClient::new(Variant::HomeKit, "Pair-Setup", "1111", |_| ());
    assert!(matches!(client, Err(CryptoError::Random)));
}

#[test]
fn proofs_are_compared_whole() {
    assert!(same_bytes(b"abc", b"abc"));
    assert!(!same_bytes(b"abc", b"abd"));
    assert!(!same_bytes(b"abc", b"ab"));
    assert!(!same_bytes(b"", b"a"));
}

#[test]
fn sound_key_reaches_the_owner_of_the_rsa_key() {
    let private = PrivateDecryptingKey::generate(KeySize::Rsa2048).unwrap();
    let public = {
        use aws_lc_rs::encoding::{AsDer, PublicKeyX509Der};
        let der: PublicKeyX509Der = private.public_key().as_der().unwrap();
        // The modulus follows 33 bytes of header, the exponent the modulus and two more.
        let der = der.as_ref().to_vec();
        RsaKey::new(&der[33..289], &der[291..]).unwrap()
    };
    let cipher = AudioCipher::new(&public, system_random).unwrap();
    assert_eq!(cipher.wrapped_key.len(), 256);
    let mut out = [0; 256];
    let key = OaepPrivateDecryptingKey::new(private)
        .unwrap()
        .decrypt(&OAEP_SHA1_MGF1SHA1, &cipher.wrapped_key, &mut out, None)
        .unwrap()
        .to_vec();
    let (mut packet, mut again) = (vec![7; 37], vec![7; 37]);
    cipher.encrypt(&mut packet).unwrap();
    let same = AesCbc::new(&key.try_into().unwrap(), cipher.iv).unwrap();
    same.encrypt(&mut again).unwrap();
    assert_eq!(packet, again);
    assert_eq!(packet[32..], [7; 5]);
    assert_ne!(packet[..16], [7; 16]);
    // Every packet starts again from the same IV.
    let mut second = vec![7; 37];
    cipher.encrypt(&mut second).unwrap();
    assert_eq!(packet, second);
    let mut short = [7; 15];
    cipher.encrypt(&mut short).unwrap();
    assert_eq!(short, [7; 15]);
}

#[test]
fn airport_key_and_auth_setup() {
    assert_eq!(
        AudioCipher::new(&RsaKey::airport().unwrap(), system_random)
            .unwrap()
            .wrapped_key
            .len(),
        256
    );
    let body = auth_setup_body(|bytes| bytes.copy_from_slice(&hx::<32>(SECRET_A))).unwrap();
    assert_eq!(hex(body), format!("01{PUBLIC_A}"));
}

#[test]
fn ciphers_can_move_to_a_media_thread() {
    fn movable<T: Send + 'static>() {}
    movable::<AudioCipher>();
    movable::<AesCtr>();
    movable::<HapCipher>();
    movable::<SrpClient>();
}

#[test]
fn digest_responses() {
    let credentials = Credentials {
        username: "iTunes",
        realm: "raop",
        password: "secret",
        nonce: "abcdef0123456789",
        method: "ANNOUNCE",
        uri: "rtsp://192.168.1.10/1234567890",
    };
    assert_eq!(
        credentials.response(false),
        "48db4929d978221e19ea5a74b733e6d4"
    );
    assert_eq!(
        credentials.response(true),
        "169597A773F769852149D1527A83F939"
    );
    let video = Credentials {
        username: "AirPlay",
        realm: "AirPlay",
        password: "secret",
        nonce: "n1",
        method: "POST",
        uri: "/play",
    };
    assert_eq!(
        video.header(false),
        r#"Digest username="AirPlay", realm="AirPlay", nonce="n1", uri="/play", response="17200cc8eb0755ee0e55e1fb29c91327""#
    );
    assert_eq!(
        credentials.header(false),
        "Digest username=\"iTunes\", realm=\"raop\", nonce=\"abcdef0123456789\", \
         uri=\"rtsp://192.168.1.10/1234567890\", response=\"48db4929d978221e19ea5a74b733e6d4\""
    );
}

#[test]
fn digest_challenges() {
    let challenge = |realm: Option<&str>, nonce: &str| {
        Some(Challenge {
            realm: realm.map(str::to_owned),
            nonce: nonce.to_owned(),
        })
    };
    let nonce = "MTMzMTMwODI0MCDEJP5Jo7HFo81rbAcKNKw2";
    let cases = [
        (
            format!("Digest realm=\"AirPlay\", nonce=\"{nonce}\""),
            challenge(Some("AirPlay"), nonce),
        ),
        ("Basic realm=\"x\"".into(), None),
        ("Digest".into(), None),
        ("Digest realm=\"x\"".into(), None),
        ("Digest nonce=\"\"".into(), None),
        (
            "  dIGEST NONCE = n1 ,Realm=r".into(),
            challenge(Some("r"), "n1"),
        ),
        (
            "Digest qop, stale=,realm=\"a, nonce=x\", nonce=\"ü=1\", opaque=\"".into(),
            challenge(Some("a, nonce=x"), "ü=1"),
        ),
        ("Digest nonce=\"open".into(), challenge(None, "\"open")),
    ];
    for (header, want) in cases {
        assert_eq!(Challenge::parse(&header), want, "{header}");
    }
}

/// Random inputs with the results of the TypeScript version, from `cross.mjs`.
/// `FARSCREEN_CROSS_CRYPTO` names a fresh file to check instead of the stored one.
#[test]
fn agrees_with_the_typescript_version() {
    let fresh = std::env::var_os("FARSCREEN_CROSS_CRYPTO");
    let text = fresh.map_or_else(
        || include_str!("data/cross.txt").to_owned(),
        |path| std::fs::read_to_string(path).unwrap(),
    );
    let mut cases = 0;
    for line in text.lines().filter(|line| !line.starts_with('#')) {
        let (input, want) = line.split_once(" = ").unwrap();
        let (name, input) = input.split_once(' ').unwrap();
        let input: Vec<&str> = input.split(' ').collect();
        assert_eq!(cross_case(name, &input), want, "{line}");
        cases += 1;
    }
    assert!(cases >= 50, "only {cases} cases");
    println!("{cases} cases");
}

fn cross_case(name: &str, input: &[&str]) -> String {
    let bytes = |i: usize| unhex(input[i]);
    let text = |i: usize| String::from_utf8(bytes(i)).unwrap();
    let field = |bytes: &[u8]| match bytes {
        [] => "-".to_owned(),
        _ => hex(bytes),
    };
    let fields = |all: &[&[u8]]| all.iter().map(|b| field(b)).collect::<Vec<_>>().join(" ");
    match name {
        "srp-homekit" | "srp-legacy" => {
            let variant = match name {
                "srp-homekit" => Variant::HomeKit,
                _ => Variant::Legacy,
            };
            let client = SrpClient::with_private_key(variant, &text(0), &text(1), &hx(input[2]));
            let result = client.finish(&bytes(3), &bytes(4)).unwrap();
            fields(&[
                client.public_key(),
                &result.session_key,
                &result.proof,
                &result.expected_proof,
            ])
        }
        "hkdf" => hex(hkdf(&bytes(0), &text(1), &text(2)).unwrap()),
        "seal" => {
            let (key, nonce) = (hx(input[0]), hx(input[1]));
            let sealed = seal(&key, nonce, &bytes(2), &bytes(3)).unwrap();
            assert_eq!(open(&key, nonce, &sealed, &bytes(3)).unwrap(), bytes(2));
            hex(sealed)
        }
        "frames" => {
            let (key, pattern) = (hx(input[0]), bytes(1));
            let (mut cipher, mut reader) = (HapCipher::new(key, key), HapCipher::new(key, key));
            let mut all = Vec::new();
            for length in &input[2..] {
                let length = length.parse().unwrap();
                let message: Vec<u8> = pattern.iter().copied().cycle().take(length).collect();
                let frames = cipher.encrypt(&message).unwrap();
                assert_eq!(reader.decrypt(&frames).unwrap(), message);
                all.extend(frames);
            }
            hex(sha512(&[&all]))
        }
        "ed25519" => {
            let seed = hx(input[0]);
            let public = ed25519_public_key(&seed).unwrap();
            let signature = ed25519_sign(&seed, &bytes(1)).unwrap();
            assert!(ed25519_verify(&public, &bytes(1), &signature));
            fields(&[&public, &signature])
        }
        "x25519" => {
            let seed = hx(input[0]);
            let public = x25519_public_key(&seed).unwrap();
            fields(&[&public, &x25519(&seed, &bytes(1)).unwrap()])
        }
        "legacy-setup" => {
            let sealed = setup_seal(&bytes(0), &hx(input[1])).unwrap();
            fields(&[&sealed.encrypted, &sealed.tag])
        }
        "legacy-verify" => {
            let (seed, verify_seed) = (hx(input[0]), hx(input[1]));
            hex(verify_seal(&seed, &verify_seed, &hx(input[2]), &bytes(3)).unwrap())
        }
        "cbc" => {
            let mut packet = bytes(2);
            let cipher = AesCbc::new(&hx(input[0]), hx(input[1])).unwrap();
            cipher.encrypt(&mut packet).unwrap();
            field(&packet)
        }
        "ctr" => {
            let mut cipher = AesCtr::new(&hx(input[0]), &hx(input[1])).unwrap();
            let pictures = (2..input.len()).map(|i| field(&cipher.encrypt(&bytes(i)).unwrap()));
            pictures.collect::<Vec<_>>().join(" ")
        }
        "digest" => {
            let [username, realm, nonce, method, uri, password] = std::array::from_fn(text);
            let credentials = Credentials {
                username: &username,
                realm: &realm,
                nonce: &nonce,
                method: &method,
                uri: &uri,
                password: &password,
            };
            let responses = [credentials.response(false), credentials.response(true)];
            let header = credentials.header(false);
            fields(&[
                responses[0].as_bytes(),
                responses[1].as_bytes(),
                header.as_bytes(),
            ])
        }
        other => panic!("unknown case {other}"),
    }
}
