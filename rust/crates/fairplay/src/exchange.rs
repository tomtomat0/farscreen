// SPDX-License-Identifier: LGPL-3.0-or-later
//
// Ported from doubletake (https://github.com/omarroth/doubletake),
// internal/airplay/fpsap.go and fairplay_crypto.go, Copyright (c) the doubletake authors.
//
// This library is free software: you can redistribute it and/or modify it under the terms of the
// GNU Lesser General Public License as published by the Free Software Foundation, either version 3
// of the License, or (at your option) any later version. It is distributed WITHOUT ANY WARRANTY;
// without even the implied warranty of MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See
// the files LICENSE and NOTICE of this crate.

//! What both sides compute from the two SAPs: the confirmation in m3 and m4, the key that
//! authenticates the `ekey` record and the key that wraps the stream key in it.

use crate::Sap;
use crate::md5::{self, Mutation, State, compress, words_from_le, words_to_be};
use crate::message::xor;
use crate::sap_hash::sap_hash;
use crate::tables::{
    ByteLookup, FIRST_INPUT_MASK, FIRST_TABLES, NetworkTables, SECOND_OUTPUT_MASK, SECOND_TABLES,
    mix, substitute,
};

const DESCRIPTOR_PREFIX: [u8; 17] = [
    0xa0, 0x44, 0x9c, 0x4d, 0x09, 0xe4, 0xbd, 0x7f, 0x6e, 0xc5, 0xd0, 0xcc, 0x35, 0x9d, 0xa7, 0x46,
    0x7a,
];
const DESCRIPTOR_SUFFIX: [u8; 17] = [
    0x97, 0xb5, 0x0f, 0x84, 0xe2, 0x15, 0x5a, 0x9c, 0x24, 0x99, 0x1c, 0xf4, 0x3a, 0x09, 0x63, 0x55,
    0x47,
];
const KDF_PREFIX: [u8; 17] = [
    0xfa, 0x9c, 0xad, 0x4d, 0x4b, 0x68, 0x26, 0x8c, 0x7f, 0xf3, 0x88, 0x99, 0xde, 0x92, 0x2e, 0x95,
    0x1e,
];
const KDF_SUFFIX: [u8; 17] = [
    0xec, 0x4e, 0x27, 0x5e, 0xfd, 0xf2, 0xe8, 0x30, 0x97, 0xae, 0x70, 0xfb, 0xe0, 0x00, 0x3f, 0x1c,
    0x39,
];
const INITIAL_SESSION_KEY: [u8; 16] = [
    0xdc, 0xdc, 0xf3, 0xb9, 0x0b, 0x74, 0xdc, 0xfb, 0x86, 0x7f, 0xf7, 0x60, 0x16, 0x72, 0x90, 0x51,
];
const FIXED_BLOCK: [u8; 16] = [
    0xaf, 0xc2, 0x2b, 0xa0, 0x49, 0xef, 0xfc, 0xfb, 0xfe, 0x67, 0xac, 0x5e, 0xbe, 0xf6, 0xfb, 0xcb,
];
const MASK_SUFFIX: [u8; 15] = [
    0x57, 0xd8, 0xee, 0xcb, 0xde, 0xfb, 0xcf, 0x59, 0x1c, 0x27, 0xa2, 0xcf, 0xbe, 0xb0, 0x89,
];
const MASK_STATE: State = [0x1d4a4587, 0x92f39fcc, 0x1d87d836, 0xcdc86697];
const DIGEST_STATE: State = [0xb9f3dcdc, 0xfbdc740b, 0x60f77f86, 0x51907216];
const FIRST_POSITIONS: [usize; 16] = [0, 5, 10, 15, 4, 9, 14, 3, 8, 13, 2, 7, 12, 1, 6, 11];
const SECOND_POSITIONS: [usize; 16] = [0, 13, 10, 7, 4, 1, 14, 11, 8, 5, 2, 15, 12, 9, 6, 3];

type Block = [u8; 16];
type Masks = [Block; 9];

/// The two SAPs between a prefix and a suffix, padded like an MD5 message.
fn padded_record(prefix: &[u8; 17], sender: &Sap, receiver: &Sap, suffix: &[u8; 17]) -> [u8; 320] {
    let mut record = [0; 320];
    record[..17].copy_from_slice(prefix);
    record[17..145].copy_from_slice(sender);
    record[145..273].copy_from_slice(receiver);
    record[273..290].copy_from_slice(suffix);
    record[290] = 0x80;
    record[312..].copy_from_slice(&(290_u64 * 8).to_le_bytes());
    record
}

/// The key that authenticates the `ekey` record.
pub fn descriptor(sender: &Sap, receiver: &Sap) -> [u8; 20] {
    let record = padded_record(&DESCRIPTOR_PREFIX, sender, receiver, &DESCRIPTOR_SUFFIX);
    let mut state = words_from_le(&INITIAL_SESSION_KEY);
    let blocks = record.as_chunks::<64>().0;
    for block in blocks {
        state = md5::add(state, words_from_le(&sap_hash(block)));
        state = compress(state, block, Mutation::Cycle);
    }
    // The last block goes in twice, and one word of the state in between is kept.
    let first = state[0];
    if let Some(last) = blocks.last() {
        state = compress(state, last, Mutation::Cycle);
    }
    let mut out = [0; 20];
    out[..4].copy_from_slice(&first.to_be_bytes());
    out[4..].copy_from_slice(&words_to_be(state));
    out
}

/// The key that wraps the stream key inside `ekey`.
pub fn wrapping_key(sender: &Sap, receiver: &Sap) -> Block {
    let record = padded_record(&KDF_PREFIX, sender, receiver, &KDF_SUFFIX);
    let mut state = words_from_le(&INITIAL_SESSION_KEY);
    for block in record.as_chunks::<64>().0 {
        let hashed = words_from_le(&sap_hash(block));
        state = md5::add(compress(state, block, Mutation::Kdf), hashed);
    }
    words_to_be(state)
}

fn masks_for(seed: &[u8; 20]) -> Masks {
    std::array::from_fn(|i| {
        let mut block = [0; 64];
        block[..20].copy_from_slice(seed);
        block[20] = i as u8;
        block[21..36].copy_from_slice(&MASK_SUFFIX);
        block[36] = 0x80;
        block[56..60].copy_from_slice(&0x320_u32.to_le_bytes());
        words_to_be(compress(MASK_STATE, &block, Mutation::Swap))
    })
}

fn digest32(left: &Block, right: &Block) -> Block {
    let mut block = [0; 64];
    block[..16].copy_from_slice(left);
    block[16..32].copy_from_slice(right);
    block[32] = 0x80;
    block[56..60].copy_from_slice(&0x100_u32.to_le_bytes());
    words_to_be(compress(DIGEST_STATE, &block, Mutation::Swap))
}

fn mix_state(tables: &NetworkTables, state: &Block) -> Block {
    std::array::from_fn(|i| {
        let (word, place) = (i - i % 4, i % 4);
        (0..4).fold(0, |mixed, j| {
            mixed ^ mix(tables.mix_columns[j][place], state[word + j])
        })
    })
}

/// Its tables are numbered by input byte, those of the second network by output byte.
fn first_network(masks: &Masks) -> Block {
    let pick = |tables: &[ByteLookup; 16], state: &Block| {
        FIRST_POSITIONS.map(|input| substitute(tables[input], state[input]))
    };
    let mut state = xor(&FIXED_BLOCK, &FIRST_INPUT_MASK);
    for (tables, mask) in FIRST_TABLES.round_substitution.iter().zip(masks) {
        state = xor(&mix_state(&FIRST_TABLES, &pick(tables, &state)), mask);
    }
    pick(&FIRST_TABLES.final_substitution, &state)
}

fn second_network(initial: &Block, masks: &Masks) -> Block {
    let pick = |tables: &[ByteLookup; 16], state: &Block| -> Block {
        std::array::from_fn(|output| substitute(tables[output], state[SECOND_POSITIONS[output]]))
    };
    let mut state = *initial;
    for (tables, mask) in SECOND_TABLES.round_substitution.iter().zip(masks).rev() {
        state = mix_state(&SECOND_TABLES, &xor(&pick(tables, &state), mask));
    }
    xor(
        &pick(&SECOND_TABLES.final_substitution, &state),
        &SECOND_OUTPUT_MASK,
    )
}

/// The 20 bytes that m3 ends with and m4 repeats.
pub fn confirmation(sender: &Sap, receiver: &Sap) -> [u8; 20] {
    let masks = masks_for(&descriptor(sender, receiver));
    let left = digest32(&first_network(&masks), &FIXED_BLOCK);
    let whitebox = second_network(&left, &masks);
    let mut out = [0; 20];
    out[..4].copy_from_slice(&whitebox[..4]);
    out[4..].copy_from_slice(&digest32(&left, &whitebox));
    out
}
