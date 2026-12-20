// SPDX-License-Identifier: LGPL-3.0-or-later
//
// Ported from doubletake (https://github.com/omarroth/doubletake),
// internal/airplay/fairplay_md5.go, Copyright (c) the doubletake authors.
//
// This library is free software: you can redistribute it and/or modify it under the terms of the
// GNU Lesser General Public License as published by the Free Software Foundation, either version 3
// of the License, or (at your option) any later version. It is distributed WITHOUT ANY WARRANTY;
// without even the implied warranty of MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See
// the files LICENSE and NOTICE of this crate.

//! The compression function of MD5 with two changes: message words are read big endian, and the
//! message is rearranged after round 31. So a normal MD5 cannot be used.

pub type State = [u32; 4];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mutation {
    Swap,
    Cycle,
    Kdf,
}

const SHIFTS: [[u32; 4]; 4] = [
    [7, 12, 17, 22],
    [5, 9, 14, 20],
    [4, 11, 16, 23],
    [6, 10, 15, 21],
];

const K: [u32; 64] = [
    0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613, 0xfd469501,
    0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193, 0xa679438e, 0x49b40821,
    0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d, 0x02441453, 0xd8a1e681, 0xe7d3fbc8,
    0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed, 0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a,
    0xfffa3942, 0x8771f681, 0x6d9d6122, 0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70,
    0x289b7ec6, 0xeaa127fa, 0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665,
    0xf4292244, 0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
    0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb, 0xeb86d391,
];

pub fn compress(state: State, block: &[u8; 64], mutation: Mutation) -> State {
    let mut message: [u32; 16] = std::array::from_fn(|i| {
        let at = 4 * i;
        u32::from_be_bytes([block[at], block[at + 1], block[at + 2], block[at + 3]])
    });
    let [mut a, mut b, mut c, mut d] = state;
    for (round, k) in K.iter().enumerate() {
        let (f, word) = match round / 16 {
            0 => ((b & c) | (!b & d), round),
            1 => ((d & b) | (!d & c), 5 * round + 1),
            2 => (b ^ c ^ d, 3 * round + 5),
            _ => (c ^ (b | !d), 7 * round),
        };
        let sum = a
            .wrapping_add(f)
            .wrapping_add(*k)
            .wrapping_add(message[word & 15]);
        let next = b.wrapping_add(sum.rotate_left(SHIFTS[round / 16][round % 4]));
        (a, b, c, d) = (d, next, b, c);
        if round == 31 {
            mutate(&mut message, [a, b, c, d], mutation);
        }
    }
    add(state, [a, b, c, d])
}

fn mutate(message: &mut [u32; 16], state: State, mutation: Mutation) {
    let nibble = |word: usize, shift: u32| (state[word] >> shift) as usize & 15;
    let picked: [usize; 8] = std::array::from_fn(|i| nibble(i % 4, if i < 4 { 0 } else { 4 }));
    match mutation {
        Mutation::Swap => {
            for (i, j) in picked.into_iter().enumerate() {
                message.swap(i, j);
            }
        }
        Mutation::Cycle => {
            let first = message[picked[0]];
            for pair in picked.windows(2) {
                message[pair[0]] = message[pair[1]];
            }
            message[picked[7]] = first;
        }
        Mutation::Kdf => {
            message.swap(nibble(0, 0), nibble(1, 0));
            message.swap(nibble(2, 0), nibble(3, 0));
            for shift in [4, 8, 12] {
                message.swap(nibble(0, shift), nibble(1, shift));
            }
        }
    }
}

/// Word by word, wrapping.
pub fn add(a: State, b: State) -> State {
    std::array::from_fn(|i| a[i].wrapping_add(b[i]))
}

pub fn words_from_le(bytes: &[u8; 16]) -> State {
    std::array::from_fn(|i| {
        let at = 4 * i;
        u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
    })
}

pub fn words_to_be(words: State) -> [u8; 16] {
    std::array::from_fn(|i| words[i / 4].to_be_bytes()[i % 4])
}
