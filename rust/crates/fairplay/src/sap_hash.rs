// SPDX-License-Identifier: LGPL-3.0-or-later
//
// Ported from doubletake (https://github.com/omarroth/doubletake),
// internal/airplay/fairplay_sap.go, Copyright (c) the doubletake authors.
//
// This library is free software: you can redistribute it and/or modify it under the terms of the
// GNU Lesser General Public License as published by the Free Software Foundation, either version 3
// of the License, or (at your option) any later version. It is distributed WITHOUT ANY WARRANTY;
// without even the implied warranty of MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See
// the files LICENSE and NOTICE of this crate.

//! The proprietary SAP hash. It is not a standard cryptographic hash.
//!
//! Go computes this in wrapping bytes. Here everything is `i32` and [`b`] cuts down to a byte
//! exactly where Go does, since some steps need the wider value first.

const SEED: [u8; 21] = [
    0xed, 0x25, 0xd1, 0xbb, 0xbc, 0x27, 0x9f, 0x02, 0xa2, 0xa9, 0x11, 0x00, 0x0c, 0xb3, 0x52, 0xc0,
    0xbd, 0xe3, 0x1b, 0x49, 0xc7,
];
const HASH: [i32; 20] = [
    0x96, 0x5f, 0xc6, 0x53, 0xf8, 0x46, 0xcc, 0x18, 0xdf, 0xbe, 0xb2, 0xf8, 0x38, 0x62, 0xec, 0x22,
    0x93, 0xd1, 0x20, 0x8f,
];
const MATRIX: [i32; 35] = [
    0x43, 0x54, 0x62, 0x7a, 0x18, 0xc3, 0xd6, 0xb3, 0x9a, 0x56, 0xf6, 0x1c, 0x14, 0x3f, 0x0c, 0x1d,
    0x3b, 0x36, 0x83, 0xb1, 0x39, 0x51, 0x4a, 0xaa, 0x09, 0x3e, 0xfe, 0x44, 0xaf, 0xde, 0xc3, 0x20,
    0x9d, 0x42, 0xb8,
];

/// Length of the expanded message.
const WORK: usize = 210;

/// Every value is a byte.
struct Circuit {
    hash: [i32; 20],
    matrix: [i32; 35],
    aux: [i32; 10],
    work: [i32; WORK],
}

/// The low byte, as Go's byte arithmetic wraps.
fn b(value: i32) -> i32 {
    value & 0xff
}

fn rotl8(value: i32, count: i32) -> i32 {
    let count = count & 7;
    b((value << count) | (value >> (8 - count)))
}

fn rotate_or_zero(value: i32, count: i32) -> i32 {
    if b(count) == 0 {
        0
    } else {
        rotl8(value, count)
    }
}

/// `count` is at most 7. The shifted value stays wide until the remainder is taken.
fn wide_seed(value: i32, count: i32) -> i32 {
    let wide = if count == 0 {
        0
    } else {
        (value << count) | (value >> (8 - count))
    };
    i32::from(SEED[wide as usize % SEED.len()])
}

fn si(index: i32) -> i32 {
    i32::from(SEED[b(index) as usize % SEED.len()])
}

fn majority(x: i32, y: i32, z: i32) -> i32 {
    b(x ^ ((x ^ y) & (x ^ z)))
}

fn select_bits(mask: i32, if_set: i32, if_clear: i32) -> i32 {
    b(if_clear ^ ((if_set ^ if_clear) & mask))
}

fn square(value: i32) -> i32 {
    b(value * value)
}

fn cube(value: i32) -> i32 {
    b(value * value * value)
}

fn neg(value: i32) -> i32 {
    b(-value)
}

fn not(value: i32) -> i32 {
    b(!value)
}

fn div(value: i32, by: i32) -> i32 {
    b(value) / by
}

impl Circuit {
    fn hi(&self, index: i32) -> i32 {
        self.hash[b(index) as usize % 20]
    }
    fn h(&self, at: usize) -> i32 {
        self.hi(self.work[at])
    }
    fn m(&self, at: usize) -> i32 {
        self.matrix[self.work[at] as usize % 35]
    }
    fn s(&self, at: usize) -> i32 {
        si(self.work[at])
    }
    fn ma(&self, at: usize) -> i32 {
        self.matrix[self.aux[at] as usize % 35]
    }
}

pub fn sap_hash(block: &[u8; 64]) -> [u8; 16] {
    let mut c = Circuit {
        hash: HASH,
        matrix: MATRIX,
        aux: [0; 10],
        work: std::array::from_fn(|i| i32::from(block[(i & 63) ^ 3])),
    };
    for i in 0..840_u32 {
        // The index wraps at 2^32 before the remainder, so this is not a distance modulo 210.
        let back = |by: u32| c.work[i.wrapping_sub(by) as usize % WORK];
        let (x, y, z, w) = (back(155), back(57), back(13), back(0));
        c.work[i as usize % WORK] = b(rotl8(y, 5) + (rotl8(z, 3) ^ w) - rotl8(x, 7));
    }
    nonlinear_circuit(&mut c);

    let mut out = [0; 16];
    out[..3].copy_from_slice(&c.aux[..3]);
    out[4..11].copy_from_slice(&c.aux[3..]);
    for value in &mut out {
        *value = b(*value + 0xe1);
    }
    out[3] = 0x3d;
    out[11] = 0x3c;
    out[10] ^= c.aux[3] ^ 133;
    for (i, work) in c.work.iter().enumerate() {
        let matrix = c.matrix.get(i).unwrap_or(&0);
        let hash = c.hash.get(i).unwrap_or(&0);
        out[i & 15] ^= work ^ matrix ^ hash;
    }
    for i in 0..256_usize {
        let back = |by: usize| out[i.wrapping_sub(by) & 15];
        let mixed = rotl8(back(7), 1) ^ rotl8(back(5), 6) ^ rotl8(back(1), 5);
        out[i & 15] ^= mixed;
    }
    out.map(|value| value as u8)
}

/// Statement by statement as in the origin. The order matters: later lines read what earlier ones
/// wrote.
fn nonlinear_circuit(c: &mut Circuit) {
    c.matrix[12] =
        b(0x14 + (select_bits(92, c.work[64], div(c.work[99], 3)) & wide_seed(c.s(206), 4)));
    c.work[4] = b(2 * square(div(c.work[99], 5)));
    c.work[153] = b(c.work[153] ^ b(square(c.m(203)) * c.work[190]));
    c.hash[3] = b(0x13 ^ ((c.s(205) >> 1) & 0x10));
    c.work[33] = b(c.work[33] - (c.s(36) & !9));
    c.aux[5] = b(((c.m(67) & !2) | 1 | ((c.h(181) >> 6) & 2) | (c.hash[3] & 0x10)) - 15);
    c.matrix[12] = 0x07;
    c.work[2] = b(c.work[2] - 64);
    c.hash[19] = c.s(58);
    c.aux[4] = b(92 - c.m(32));
    c.aux[9] = b(c.m(15) + 0x9e);
    c.work[34] = b(c.work[34] + div(si(c.aux[9]), 5));
    c.hash[19] = b(c.hash[19] + (0xe6 ^ ((c.hi(c.aux[9]) >> 1) & 0x66)));
    c.work[15] =
        b(c.work[15] ^ b(b(3 * rotate_or_zero(c.work[72], neg(c.s(190)) & 7)) - b(9 * c.s(126))));
    c.hash[15] = b(c.hash[15] ^ cube(c.m(181)));
    c.matrix[4] = b(c.matrix[4] ^ div(c.work[202], 3));
    c.matrix[1] = b(c.matrix[1] + cube(majority(b(92 - c.hi(c.aux[4])), not(c.work[105]), 0xc6)));
    c.hash[19] = b(c.hash[19] ^ b(((224 | (c.s(92) & 27)) * c.m(41)) / 3));
    c.work[140] = b(c.work[140] + rotate_or_zero(92, neg(c.work[5]) & 7));
    c.matrix[12] = b(c.matrix[12] + majority(not(c.work[4]) ^ c.m(12), c.work[182], 192));
    c.work[36] = b(c.work[36] + 125);
    c.work[124] = rotl8(
        majority(majority(c.work[138], c.hash[15], 74), c.h(43), 95),
        4,
    );
    let aux_hash = c.hi(c.aux[9]);
    c.aux[1] = b(0x4c & !(aux_hash & b(c.s(68) << 1)));
    c.aux[2] = b(222
        - majority(
            b((c.work[177] + c.s(79)) >> 1),
            b((3 * c.work[148]) / 5),
            c.matrix[1],
        ));
    c.matrix[16] =
        b(c.matrix[16] + b(((c.ma(4) & !0x60) | aux_hash | 8) - (rotl8(c.work[33], 2) | 128)));
    c.hash[14] = b(c.hash[14] ^ c.ma(2));
    c.work[19] = b(c.work[19]
        + majority(
            rotate_or_zero(si(c.h(201)), b(c.m(112) << 1) & 6),
            div((c.h(208) & !0x7c) | (c.h(164) & 0x7c), 5),
            37,
        ));
    c.matrix[8] = b(rotate_or_zero(140, neg(square(c.s(45))) & 7) ^ c.aux[4]);
    c.work[190] = 56;
    c.work[53] = not(div(c.h(83) | 204, 5));
    c.hash[13] = b(c.hash[13] + c.h(41));
    c.hash[10] = div(majority(c.ma(4), c.work[2], c.aux[2]), 15);
    c.aux[3] = b(92 - square(0x28 | (c.ma(1) & (0x12 | (c.s(2) & 4)))));
    let seed_bits = si(c.aux[4]);
    c.matrix[13] = b(c.matrix[13] ^ seed_bits);
    c.aux[6] = b(92 + square(majority(b(c.m(179) - 38), c.aux[2], 177)));
    let expansion_bits = majority(b(c.aux[3] + (c.aux[4] & 74)), not(seed_bits), 121);
    c.work[47] = b(c.work[47] ^ b(c.m(89) + majority(expansion_bits ^ 0xa6, c.aux[4], 4)));
    c.aux[7] = b(div(seed_bits, 3)
        - c.ma(9)
        - (0x14 | (c.work[151] & ((c.aux[4] & 0x88) | 0x62)) | (c.aux[4] & 0x22)));
    let expanded_selector = b(expansion_bits ^ ((c.aux[4] & 0xca) >> 1) ^ 75);
    c.aux[9] = b(c.aux[9]
        + (0x80
            | (majority(c.aux[7], c.work[151], 0x20) & 0x64)
            | (seed_bits & 0x44)
            | (c.ma(9) & 0x1b)));
    c.matrix[33] = b(c.matrix[33] ^ c.work[26]);
    c.matrix[30] = b(b(div(c.aux[9], 3) - ((c.aux[4] & !8) | 0x13)) ^ c.h(122));
    c.work[22] = b((c.m(90) & 0x1b) | 0x44);
    let mut wide = select_bits(71, c.matrix[expanded_selector as usize % 35], si(c.aux[5]));
    c.matrix[18] = b(c.matrix[18] + b((wide * wide * wide) / 2));
    c.matrix[5] = b(c.matrix[5] - c.s(92));
    c.matrix[18] = b(c.matrix[18]
        ^ b(
            select_bits(c.aux[3], c.ma(3), select_bits(16, c.m(183), c.work[41]))
                * select_bits(expanded_selector, c.h(59), c.work[17]),
        ));
    c.matrix[22] = b(majority(
        select_bits(c.hash[14] | 28, (c.work[7] & 28) | 0x82, c.h(93)),
        rotate_or_zero(c.ma(4), rotate_or_zero(c.work[11], neg(c.m(28)) & 7) & 7),
        c.matrix[33],
    ) + 74);
    c.hash[15] = b(c.hash[15]
        - majority(
            majority(c.aux[3], c.aux[4], 214),
            si(c.h(39) ^ 217),
            c.aux[6],
        ));

    let hash9 = c.hi(c.aux[9]);
    let indexed_hash = c.hi(b(div(c.aux[4], 3) - (c.aux[9] | c.work[22]))
        ^ c.aux[6]
        ^ (((c.m(57) | hash9) & (0x52 | (c.aux[9] & 0x0d)))
            | (((c.m(57) & hash9) | c.aux[9]) & 0x20)));
    c.aux[6] = square(square(c.h(99))) | c.ma(9);
    c.aux[1] = b(c.aux[1]
        + b(rotate_or_zero(c.h(151) | c.s(202), c.h(50) & 7)
            + majority(
                c.h(4),
                b((select_bits(c.matrix[16], indexed_hash, c.m(138))
                    + select_bits(17, c.work[33], c.s(39)))
                    / 5),
                147,
            )));
    c.aux[0] = select_bits(
        c.hash[10] & 7,
        c.ma(6) & c.h(209),
        select_bits(
            0x47,
            rotate_or_zero(c.s(127), c.ma(6) & 7),
            b(si(c.ma(5)) << 1),
        ),
    );
    let selected_square = select_bits(198, square(c.m(14)), c.h(145) ^ c.aux[0]);
    let seed9 = si(c.aux[9]);
    let hash3 = c.hi(c.aux[3]);
    c.matrix[2] =
        b(c.matrix[2] + ((b(hash3 << 1) & ((c.work[25] & 0x96) | (seed9 & 8))) | (seed9 & 0x40)));
    c.matrix[14] = b(c.matrix[14] - select_bits(34, c.work[97], c.ma(3) & (c.aux[0] ^ c.m(100))));
    c.work[23] =
        b(c.work[23]
            ^ b(majority(majority(c.s(17), hash3, c.aux[0]), div(c.work[50], 3), 0x76) << 1));
    c.hash[17] = 115;
    c.hash[13] = ((majority(c.hi(c.aux[7]), c.work[10], 82) >> 1) & 0x68) | (c.h(39) & 0x17);
    c.matrix[33] = b(c.matrix[33] - (c.work[113] & 9));
    c.matrix[28] = b(c.matrix[28] - ((c.aux[3] & !0x20) | ((c.work[110] >> 1) & 0x20)));
    c.work[95] = si(c.aux[3]);
    c.hash[15] = majority(b(c.work[95] - 48), not(c.work[184]), 189)
        & cube(majority(c.aux[7], si(c.aux[1]), 0xaa));
    c.matrix[22] = b(c.matrix[22] + c.work[183]);
    c.aux[4] = b(c.aux[4] ^ b(3 * c.s(1)));
    c.aux[5] =
        b(c.aux[5] + b(b(b(198 * majority(c.s(178), c.ma(1), 209)) * c.h(13)) * (c.s(26) >> 1)));
    c.aux[8] = select_bits(10, c.ma(3), c.ma(9));
    c.matrix[18] =
        b(c.matrix[18] - select_bits(c.hash[15], div(c.aux[5], 15), cube(c.hi(c.aux[6]) | 81)));
    c.aux[1] = b(c.aux[1] + b(div(si(c.hi(c.aux[1])), 3) - c.h(160)));
    c.hash[16] = b(147
        - majority(
            c.aux[0],
            majority(c.s(69), c.work[172], b(c.aux[2] - selected_square + 77)),
            0xc2 | (c.aux[0] & 5),
        ));
    c.hash[3] = b(c.hash[3]
        - wide_seed(
            majority(c.s(155), c.work[105], 141),
            majority(c.s(168), c.h(29), 6) & 7,
        ));
    c.work[5] = b(rotate_or_zero(0x38, neg(div(c.h(61), 5)) & 7) ^ div(not(c.ma(8)), 5));
    c.work[198] = b(c.work[198] + c.work[3]);
    wide = 162 | c.ma(9);
    c.work[164] = b(c.work[164] + b((wide * wide) / 5));
    c.aux[2] = majority(rotate_or_zero(139, neg(c.aux[5]) & 6), c.hi(c.aux[3]), 12)
        | select_bits(95, cube(seed9), c.hi(c.aux[7]));
    c.matrix[12] = b(c.matrix[12]
        + div(
            16 | ((c.work[103] | 60) & (c.aux[2] | (c.work[103] & 32))),
            3,
        ));
    c.work[143] = b(c.work[143]
        - (0x12
            | (select_bits(
                c.aux[9],
                select_bits(c.matrix[8], c.work[35], c.aux[7]),
                div(c.aux[8], 3),
            ) & (0x4d | ((c.work[172] >> 1) & 0x20)))));
    c.matrix[29] = 162;
    c.hash[15] = b(c.hash[15]
        + majority(
            c.m(149) ^ square(c.work[43]),
            select_bits(95, c.h(125), si(c.aux[1])) >> 1,
            115,
        ));
    c.aux[9] = b(c.aux[9] - c.hi(c.aux[7]));
    c.hash[7] = b(c.hash[7] - square(rotate_or_zero(c.ma(5), b(neg(c.m(17)) * (c.m(17) & 1)))));
    c.matrix[8] = b(c.matrix[8] + b(cube(c.s(202)) - c.work[184]));
    c.hash[16] = b(c.m(102) << 1) & 0x84;
    c.aux[6] = b(c.aux[6] ^ (si(c.aux[7]) >> 1));
    c.hash[7] = b(c.hash[7] - b(c.h(191) - select_bits(177, si(si(c.aux[1])), b(c.s(80) << 1))));
    c.hash[6] = c.h(119);
    c.hash[12] = (c.hi(c.aux[8]) ^ b(c.m(71) + c.m(15)))
        & majority((c.work[118] & !0x2c) | 2, square(c.hi(c.aux[9])), 27);
    let digest_index = div(
        select_bits(0xa9, b(c.s(57) * 231), majority(c.work[32], c.ma(1), 23)),
        5,
    );
    let seed_sample = si(c.aux[6]);
    c.aux[5] = b(majority(
        (seed_sample & 0x1c) | (c.h(82) & 0xa2) | (si(digest_index) & 0x41),
        majority(cube(c.hi(c.aux[7])), c.work[82], 92),
        192,
    ) ^ digest_index);
    c.matrix[25] = b(c.matrix[25]
        ^ b(b(b(2 * c.hi(c.aux[9])) * c.work[5])
            - (rotate_or_zero(c.aux[4], seed_sample & 7) & b(c.aux[3] + 110))));
}
