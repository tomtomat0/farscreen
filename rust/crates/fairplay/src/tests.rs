// SPDX-License-Identifier: LGPL-3.0-or-later
//
// Ported from doubletake (https://github.com/omarroth/doubletake),
// internal/airplay/*_test.go, Copyright (c) the doubletake authors.
//
// This library is free software: you can redistribute it and/or modify it under the terms of the
// GNU Lesser General Public License as published by the Free Software Foundation, either version 3
// of the License, or (at your option) any later version. It is distributed WITHOUT ANY WARRANTY;
// without even the implied warranty of MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See
// the files LICENSE and NOTICE of this crate.

//! The test vectors published with doubletake. Several of them were generated independently by the
//! C program playfair. Besides those, a comparison with the TypeScript version.

use aws_lc_rs::digest::{Context, SHA256, digest};

use crate::exchange::{confirmation, descriptor, wrapping_key};
use crate::md5::{self, Mutation, words_from_le};
use crate::message::{Mode, decrypt, encrypt};
use crate::sap_hash::sap_hash;
use crate::session::{new_record, unwrap_unchecked, wrap_key};
use crate::tables::{FIRST_INPUT_MASK, FIRST_TABLES, SECOND_TABLES, mix, substitute};
use crate::{FairPlayError, FairPlayReceiver, FairPlaySender, Sap, stream_master_key};

const REFERENCE_RECEIVER_SAP: &str = "0001cc342a5e5b1a6773c20e21b8224df862481864ef810aae2e3703c8819c23539de5f5d749bc5b\
        7a266c496283ce7f03937ae1f616de0c15ff338ccaffb09eaabbe40f5d5f558fb97f1731f8f7da60\
        a0ec6579c33ea98312c3b67135a6694ff82305d9ba5c615fa254d2b1834583cee42d4426c835a7a5\
        f6c8421c0da3f1c7";
const REFERENCE_LOCAL_SAP: &str = "0001e4e3dd688293e6fa66b95ba41768e587c65f750218ff1be21543d573cefb087bd36e0c6363c3\
        c8242f4abcfa6d660b801032015405eb4ab04dda7aeff38ffb36f4cfa48f0b5d92ae363f68b45925\
        bbe6413ab6bdc4968f548d21e67d20f1912b6820e53f1013cde29df7350a9b9fa7c51320aea62d29\
        49786c87642e34ba";

fn unhex(text: &str) -> Vec<u8> {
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

fn mode(number: u8) -> Mode {
    Mode::try_from(number).unwrap()
}

/// `len` bytes, each computed from its index.
fn pattern<const N: usize>(byte: impl Fn(usize) -> usize) -> [u8; N] {
    std::array::from_fn(|i| byte(i) as u8)
}

/// Mode, SAP body and confirmation of a captured m2 or m3.
fn body_at(record: &[u8], at: usize) -> Sap {
    record[at..at + 128].try_into().unwrap()
}

fn md5_bytes(state: &[u8; 16], block: &[u8; 64], mutation: Mutation) -> [u8; 16] {
    let words = md5::compress(words_from_le(state), block, mutation);
    std::array::from_fn(|i| words[i / 4].to_le_bytes()[i % 4])
}

#[test]
fn the_tables_expand_to_the_published_checksum() {
    let every = |table: &dyn Fn(u8) -> u8| pattern::<256>(|value| usize::from(table(value as u8)));
    let mut all = FIRST_INPUT_MASK.to_vec();
    for tables in [&FIRST_TABLES, &SECOND_TABLES] {
        for table in tables.round_substitution.iter().flatten() {
            all.extend(every(&|value| substitute(*table, value)));
        }
        for table in &tables.mix_columns {
            all.extend(pattern::<1024>(|i| {
                usize::from(mix(table[i % 4], (i / 4) as u8))
            }));
        }
        for table in &tables.final_substitution {
            all.extend(every(&|value| substitute(*table, value)));
        }
    }
    assert_eq!(all.len(), 90128);
    assert_eq!(
        hex(digest(&SHA256, &all)),
        "28d0986abebe30458348dfa2957aa1d52d6f3ad5a9468c5d8a9c4139b7ca2b43"
    );
}

#[test]
fn md5_and_sap_hash() {
    let block = pattern(|i| i * 3 + 1);
    assert_eq!(
        hex(md5_bytes(&pattern(|i| i), &block, Mutation::Kdf)),
        "f6f728cb5a4397b675664f9291b859aa"
    );
    assert_eq!(hex(sap_hash(&block)), "75498a4e218773030e9cdf04f0c49367");
}

#[test]
fn sap_hash_corpus() {
    let mut corpus = Context::new(&SHA256);
    let mut state = 0x6a09_e667_f3bc_c909_u64;
    for _ in 0..64 {
        let mut block = [0; 64];
        for byte in &mut block {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            *byte = state as u8;
        }
        corpus.update(&sap_hash(&block));
    }
    assert_eq!(
        hex(corpus.finish()),
        "36ad2a7920076af59452d9f0c91e3b7d1aebc53f9143bd6819e39119d4535c92"
    );
}

#[test]
fn message_cipher_in_all_modes() {
    let cases = [
        (
            "b66a3295ffa6b56e02ed1b3d67fef74b90fe148570de65e6773669126a4905d8405644cae0b2f5ed\
        6109c099c7aea7398dac8d623fbd69b87242b374d98f89502bb5a63e29c46a8ed0e98466966191ec\
        1e6c8675087fde21337db1c8fab4c21db824026335f6fc37e2e5b6f53357d06994bd383d6029a0af\
        f654fb1521bcdde4",
            "f7dd1ccb9e745f7951a6e325d73a1f5f",
        ),
        (
            "0f95c6ddc8987eda18577da2db074e7c04715af8b3914a73be1b3d6c111953017ee0a39dfcab3e0d\
        57f2f9fbd59c5e18101788c2ab8e3cbb403bcb48b53f3e5bf74f949e79fa5ca679df4bfcb33a69b1\
        442675d03f948fe5bd0c5ffb64b73a5ab58f46d6baae097b599624147c2487991163ecffc4d96624\
        0f9526346a10fdb0",
            "b44ad891396f097aa309bc132f5b8889",
        ),
        (
            "40f18751b44d733e0aa0416401a7d3f40375fad3ce56900602578bca14660909820e6ef3a5e943ca\
        fef5370f72c52177d9b82278b414811201a3d99202bedcca26a4d1ad08bc2669f4bae6ca54b8a120\
        d0425edb6082f51f5aecdb547bfdb319099c9ea2729ae6a1c4480827ce9991e273843cf1c7d74ebb\
        ebc2657659bcea9f",
            "d38cd8efecdb20f333273c4312d9b236",
        ),
        (
            "70a3c30edf0e1dfa1785ce4336ed547062672a47f714a0c1f89a83d95691103dfe5cf653d4cb8299\
        793faf33fd0d4482ef5333b41ab094a90e1baf996bcf4989783f6918397fbacddaf00a2b97556dd8\
        099841578bc5eb1444912b47298eaf356fdd6701bb3f64e725a80eb4c6f3556195de35c93e7cc703\
        bdd24351468e9847",
            "769e2fe4c5ad7fbe6fd6772d00f529f4",
        ),
    ];
    for (number, (plain, key)) in (0..).zip(cases) {
        let mode = mode(number);
        let body = pattern(|i| (i + 16) * 5 + 7);
        let decrypted = decrypt(mode, &body);
        assert_eq!(hex(decrypted), plain, "mode {number}");
        assert_eq!(encrypt(mode, &decrypted), body, "mode {number}");
        let wrapping = wrapping_key(&decrypted, &hx(REFERENCE_RECEIVER_SAP));
        assert_eq!(hex(wrapping), key, "mode {number}");
    }
}

#[test]
fn key_unwrapping() {
    let sender = decrypt(mode(3), &pattern(|i| (i + 16) * 5 + 7));
    let receiver = hx(REFERENCE_RECEIVER_SAP);
    let raw = unwrap_unchecked(&sender, &receiver, &pattern(|i| i * 7 + 3)).unwrap();
    assert_eq!(hex(raw), "903e5be94732428e9965afb262b193a4");

    // Captured from a real session.
    let m3 = unhex(
        "46504c590301030000000098018f1a9c7d0af257b31f21f5c2d2bc814c032d457835ad0b06250574\
        bbc7ab4a58cca6eead2c911d7f3e1e7ed4c058955dff3d5ceef014387a985bdb34995015e3dfbdac\
        c56047cb926e093b13e9fdb5e1eee317c018bbc87fc5453c7671647da686da3d564875d03f8aea9d\
        60092de06110bc7be0c16f391c369c75344ae47f33acfcf10e63a9b58bfce215e96001c49e4be967\
        c5067f2a",
    );
    let ekey = hx(
        "46504c59010201000000003c0000000088e4f82c8178c18b4751ac24b27c0c2a00000010c899dc69\
        65c1081de6a9d966e2ba3e34548cdbc651c322db18dc22f58fe154a60aecee18",
    );
    let sender = decrypt(mode(m3[12]), &body_at(&m3, 16));
    let raw = unwrap_unchecked(&sender, &receiver, &ekey).unwrap();
    assert_eq!(hex(raw), "8e1214398d46d72e7b1b8e32f80c8bf0");
}

#[test]
fn ekey_prefix_and_mac_key() {
    let m2 = unhex(
        "46504c5903010200000000820201cf32a25714b2524f8aa0ad7af164e37bcf4424e200047efc0ad6\
        7afcd95ded1c2730bb591b962ed63a9c4ded88ba8fc78de64d91ccfd5c7b56da88e31f5cceafc743\
        1995a01665a54e1939d25b94db64b9e45d8d063e1e6af07e9656162b0efa404275ea5a44d9591c72\
        56b9fbe6513898b80227721988571650942ad946688a",
    );
    let m3 = unhex(
        "46504c590301030000000098018f1a9c5b9228300aafe0b41f28b66a62a6cd62bf84eb623273dead\
        10b1f034a8d568126faa133f6ad5ab91acda3839817b4d9530b679fee43ac9e950f6e7aaf1381bd2\
        d3d5198a03bf5648890d19234270a3583e4651893be09c6c75463c42e544fec9abc9f7722a2cc254\
        364365ef91ded76b8c00f9674b08920fb9401e4be6d52a33f2f9ed6fadb672be45c3cde5ad94f3fe\
        a5b32ee4",
    );
    let receiver = decrypt(mode(m2[13]), &body_at(&m2, 14));
    assert_eq!(hex(receiver), REFERENCE_RECEIVER_SAP);
    let sender = decrypt(mode(m3[12]), &body_at(&m3, 16));
    let mask = hx("c853e777b9b65e7652d768d97c974f15");
    let ekey = wrap_key(&sender, &receiver, &pattern(|i| i), &mask).unwrap();
    assert_eq!(
        hex(&ekey[..56]),
        "46504c59010201000000003c00000000c853e777b9b65e7652d768d97c974f15\
         000000102a53a0008888fe26bfb1e1f825f38f50d6730059"
    );
    assert_eq!(
        hex(descriptor(&sender, &receiver)),
        "2fd95dc2c23122bc77c57b983a9188c4760db322"
    );
}

#[test]
fn confirmations() {
    let captured = unhex(
        "46504c59030102000000008202034a114c26b77d4e2eec2c8f89fdb653b5b32d3576bc176816d110\
        a14c3f53c08dbb936183bfdfe0a4f3c12e85216003b46f738c40c54da6c436d29d1b342d63c7b314\
        309ae79a33bb1787709ef077cbfe4190117a3423e270fd1a2eac44da1a7934f59dc681d1b70783f2\
        28c4d077c2d495f5285c3bf8df586fc2ebfe17fb5b65",
    );
    let sparse = |at: usize| pattern(|i| if i == at { 0x42 } else { 0 });
    let cases = [
        ([0; 128], "6f627565f3e77f5b5ede91beee7baf92e4241e0b"),
        ([0xff; 128], "dc2cc74f2ed55484f59f95b96082f0f5c017dd17"),
        (
            body_at(&captured, 14),
            "4b911e48af23d8406368aeafbb61bfcd569e3e55",
        ),
        (sparse(0), "9bfb9556b8659c2ac94b7ef9e587d71e159ea624"),
        (sparse(63), "150d9fa4eb456e73ba48de5779c5c996b16b3b23"),
        (sparse(64), "a167db30424ff8890d085c0f1c92b2c5cc06fc45"),
        (sparse(127), "d246ec5e7adc8118994b8df77146529486ac7caf"),
    ];
    let local = hx(REFERENCE_LOCAL_SAP);
    for (body, want) in cases {
        assert_eq!(hex(confirmation(&local, &decrypt(mode(3), &body))), want);
    }
    let descriptor_for = |body| hex(descriptor(&local, &decrypt(mode(3), &body)));
    assert_eq!(
        descriptor_for([0; 128]),
        "7e38958ffe4ed433743919fe7eb16376afa4eb9e"
    );
    assert_eq!(
        descriptor_for(pattern(|i| usize::from(i == 0))),
        "ea46797d726c6a9be43ffa72385ff97ce1c54f1b"
    );
}

#[test]
fn sender_follows_the_mode_of_the_receiver() {
    let entropy = pattern(|i| i + 1);
    let local: Sap = pattern(|i| if i < 2 { i } else { i - 1 });
    let remote: Sap = pattern(|i| if i < 2 { i } else { i * 7 + 3 });
    let mut sender = FairPlaySender::from_entropy(&entropy);
    assert_eq!(hex(sender.message1()), "46504c590301010000000004020003bb");
    for number in 0..4 {
        let mut m2 = new_record::<142>(2);
        m2[12] = 2;
        m2[13] = number;
        m2[14..].copy_from_slice(&encrypt(mode(number), &remote));
        let mut sender = FairPlaySender::from_entropy(&entropy);
        let m3 = sender.exchange_m3(&m2).unwrap();
        assert_eq!(hex(&m3[..12]), "46504c590301030000000098");
        assert_eq!(m3[12], number);
        assert_eq!(decrypt(mode(number), &body_at(&m3, 16)), local);
        assert_eq!(m3[144..], confirmation(&local, &remote));
    }
    let mut bad = new_record::<142>(2);
    bad[12] = 2;
    bad[13] = 4;
    assert_eq!(sender.exchange_m3(&bad), Err(FairPlayError::Mode(4)));
    bad[12] = 1;
    assert_eq!(sender.exchange_m3(&bad), Err(FairPlayError::Marker(1)));
    bad[6] = 3;
    assert_eq!(sender.exchange_m3(&bad), Err(FairPlayError::Header));
    assert_eq!(
        sender.exchange_m3(&[0; 141]),
        Err(FairPlayError::Length {
            got: 141,
            want: 142
        })
    );
    assert_eq!(
        sender.wrap_key(&[0; 16], |_| ()),
        Err(FairPlayError::NotReady)
    );
    assert_eq!(sender.confirm_m4(&[0; 32]), Err(FairPlayError::NotReady));
}

#[test]
fn wrapped_keys_are_authenticated_in_all_modes() {
    for number in 0..4 {
        let sender = decrypt(mode(number), &pattern(|i| (i + 16) * 7 + 3));
        let flip = usize::from(number);
        let receiver = pattern(|i| if i < 2 { i } else { (i * 11) ^ flip });
        let raw = hx(&format!("102132435465768798a9bacbdcedfe0{number}"));
        let ekey = wrap_key(&sender, &receiver, &raw, &pattern(|i| i + 1)).unwrap();
        assert_eq!(hex(&ekey[..16]), "46504c59010201000000003c00000000");
        let key = descriptor(&sender, &receiver);
        let mac = {
            use aws_lc_rs::hmac::{HMAC_SHA1_FOR_LEGACY_USE_ONLY, Key, sign};
            let message = [&ekey[..36], &raw[..]].concat();
            sign(&Key::new(HMAC_SHA1_FOR_LEGACY_USE_ONLY, &key), &message)
        };
        assert_eq!(&ekey[36..56], mac.as_ref());
        assert_eq!(unwrap_unchecked(&sender, &receiver, &ekey), Ok(raw));
    }
}

#[test]
fn both_sides_complete_the_exchange() {
    let mut sender = FairPlaySender::new(|bytes| bytes.fill(0x31));
    let mut receiver = FairPlayReceiver::new(|bytes| bytes.fill(0x72));
    let m2 = receiver.exchange(&sender.message1()).unwrap();
    let m3 = sender.exchange_m3(&m2).unwrap();
    assert!(!receiver.is_complete());
    let m4 = receiver.exchange(&m3).unwrap();
    sender.confirm_m4(&m4).unwrap();
    assert!(receiver.is_complete());
    assert_eq!(receiver.exchange(&m3), Err(FairPlayError::AlreadyComplete));
    let mut wrong = m4.clone();
    wrong[31] ^= 1;
    assert_eq!(sender.confirm_m4(&wrong), Err(FairPlayError::Confirmation));

    let raw = hx("102132435465768798a9bacbdcedfe0f");
    let ekey = sender.wrap_key(&raw, |bytes| bytes.fill(0xa5)).unwrap();
    assert_eq!(receiver.unwrap_key(&ekey), Ok(raw));
    for at in [16, 36, 56] {
        let mut changed = ekey;
        changed[at] ^= 1;
        assert_eq!(
            receiver.unwrap_key(&changed),
            Err(FairPlayError::Authentication)
        );
    }
    assert!(receiver.unwrap_key(&ekey[..71]).is_err());

    let mut receiver = FairPlayReceiver::new(|bytes| bytes.fill(0x72));
    assert_eq!(receiver.unwrap_key(&ekey), Err(FairPlayError::NotReady));
    receiver.exchange(&sender.message1()).unwrap();
    let mut changed = m3;
    changed[163] ^= 1;
    assert_eq!(
        receiver.exchange(&changed),
        Err(FairPlayError::Confirmation)
    );
}

#[test]
fn the_master_key_uses_the_secret_only_when_there_is_one() {
    let raw = [0xa5; 16];
    let both = [&raw[..], &[0x5a; 32]].concat();
    let mixed = digest(&aws_lc_rs::digest::SHA512, &both);
    assert_eq!(stream_master_key(&raw, None), raw);
    assert_eq!(stream_master_key(&raw, Some(&[])), raw);
    assert_eq!(
        stream_master_key(&raw, Some(&[0x5a; 32])),
        mixed.as_ref()[..16]
    );
}

#[test]
fn debug_output_has_no_secrets() {
    let sender = FairPlaySender::new(|bytes| bytes.fill(0x31));
    assert_eq!(
        format!("{sender:?}"),
        "FairPlaySender { agreed: false, .. }"
    );
}

/// Random inputs with the results of the TypeScript version, from `crypto/tests/cross.mjs`.
/// `FARSCREEN_CROSS_FAIRPLAY` names a fresh file to check instead of the stored one.
#[test]
fn agrees_with_the_typescript_version() {
    let fresh = std::env::var_os("FARSCREEN_CROSS_FAIRPLAY");
    let text = fresh.map_or_else(
        || include_str!("../tests/data/cross.txt").to_owned(),
        |path| std::fs::read_to_string(path).unwrap(),
    );
    let mut cases = 0;
    for line in text.lines().filter(|line| !line.starts_with('#')) {
        let (input, want) = line.split_once(" = ").unwrap();
        let input: Vec<&str> = input.split(' ').collect();
        let number = |i: usize| input[i].parse::<u8>().unwrap();
        let got = match input[0] {
            "md5" => {
                let mutation = [Mutation::Swap, Mutation::Cycle, Mutation::Kdf];
                let mutation = mutation[usize::from(number(1))];
                hex(md5_bytes(&hx(input[2]), &hx(input[3]), mutation))
            }
            "sap" => hex(sap_hash(&hx(input[1]))),
            "message" => {
                let (mode, plain) = (mode(number(1)), hx(input[2]));
                let body = encrypt(mode, &plain);
                assert_eq!(decrypt(mode, &body), plain);
                hex(body)
            }
            "exchange" => {
                let (sender, receiver) = (hx(input[1]), hx(input[2]));
                [
                    hex(descriptor(&sender, &receiver)),
                    hex(confirmation(&sender, &receiver)),
                    hex(wrapping_key(&sender, &receiver)),
                ]
                .join(" ")
            }
            "wrap" => {
                let (sender, receiver) = (hx(input[1]), hx(input[2]));
                hex(wrap_key(&sender, &receiver, &hx(input[3]), &hx(input[4])).unwrap())
            }
            "session" => {
                let mut sender = FairPlaySender::from_entropy(&hx(input[2]));
                let mut receiver = FairPlayReceiver::from_entropy(&hx(input[3]), mode(number(1)));
                let m1 = sender.message1();
                let m2 = receiver.exchange(&m1).unwrap();
                let m3 = sender.exchange_m3(&m2).unwrap();
                let m4 = receiver.exchange(&m3).unwrap();
                sender.confirm_m4(&m4).unwrap();
                [hex(m1), hex(m2), hex(m3), hex(m4)].join(" ")
            }
            "master" => hex(stream_master_key(&hx(input[1]), Some(&unhex(input[2])))),
            other => panic!("unknown case {other}"),
        };
        assert_eq!(got, want, "{line}");
        cases += 1;
    }
    assert!(cases >= 40, "only {cases} cases");
    println!("{cases} cases");
}
