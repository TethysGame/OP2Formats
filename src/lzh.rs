// Ported from OP2Utility (https://github.com/OutpostUniverse/OP2Utility), which is under this licence:
//
// MIT License
//
// Copyright (c) 2017 Hooman and Brett208 (Vagabond)
//
// Permission is hereby granted, free of charge, to any person obtaining a copy
// of this software and associated documentation files (the "Software"), to deal
// in the Software without restriction, including without limitation the rights
// to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
// copies of the Software, and to permit persons to whom the Software is
// furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all
// copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
// IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
// AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
// LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
// OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
// SOFTWARE.

//! LZH decompression for `.vol` entries (compression code 0x103): LZSS over a 4 KiB window
//! with codes from an adaptive Huffman tree, the LZHUF scheme. Ported from OP2Utility's
//! HuffLZ, AdaptiveHuffmanTree and BitStreamReader.
//!
//! Codes 0..256 are literal bytes; code `c >= 256` copies `c - 253` bytes from `offset + 1`
//! bytes back, where `offset` (12 bits) is an 8-bit prefix with a variable number of extra
//! bits. The window starts filled with spaces. The stream ends when its bits run out.
//!
//! The tree's counts are 16-bit and the tree is never rebuilt, as in the decoder this is
//! ported from, so the root's count would wrap on the 65,222nd code; past that the tree no
//! longer holds together (an update can run off its arrays or never finish). Decoding stops
//! there instead. No stream the game ships comes near it (its longest has about 19,000
//! codes), and shorter streams decode exactly as before.

const TERMINALS: u16 = 314;
const WINDOW: usize = 4096;

struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl BitReader<'_> {
    fn eos(&self) -> bool {
        self.pos >= self.data.len() * 8
    }

    /// Next bit, MSB first; 0 past the end.
    fn bit(&mut self) -> u32 {
        if self.eos() {
            return 0;
        }
        let bit = (self.data[self.pos >> 3] >> (7 - (self.pos & 7))) & 1;
        self.pos += 1;
        bit as u32
    }

    fn byte(&mut self) -> u32 {
        (0..8).fold(0, |acc, _| (acc << 1) | self.bit())
    }
}

struct AdaptiveHuffmanTree {
    node_count: u16,
    root: u16,
    /// Left child index (internal nodes) or `code + node_count` (leaves).
    link: Vec<u16>,
    count: Vec<u16>,
    /// Parent of each node, then (at `code + node_count`) the leaf holding each code.
    parent: Vec<u16>,
}

impl AdaptiveHuffmanTree {
    fn new(terminals: u16) -> Self {
        let node_count = terminals * 2 - 1;
        let n = node_count as usize;
        let mut t = Self {
            node_count,
            root: node_count - 1,
            link: vec![0; n],
            count: vec![0; n],
            parent: vec![0; n + terminals as usize],
        };
        for i in 0..terminals {
            let iu = i as usize;
            t.link[iu] = i + node_count;
            t.count[iu] = 1;
            t.parent[iu] = (i >> 1) + terminals;
            t.parent[iu + n] = i;
        }
        let mut left = 0u16;
        for i in terminals..node_count {
            let iu = i as usize;
            t.link[iu] = left;
            t.count[iu] = t.count[left as usize].wrapping_add(t.count[left as usize + 1]);
            t.parent[iu] = (i >> 1) + terminals;
            left += 2;
        }
        t
    }

    fn is_leaf(&self, node: u16) -> bool {
        self.link[node as usize] >= self.node_count
    }

    fn update(&mut self, code: u16) {
        let mut cur = self.parent[(code + self.node_count) as usize];
        self.count[cur as usize] = self.count[cur as usize].wrapping_add(1);
        while cur != self.root {
            let mut leader = cur;
            while self.count[cur as usize] > self.count[leader as usize + 1] {
                leader += 1;
            }
            self.swap(cur, leader);
            cur = self.parent[leader as usize];
            self.count[cur as usize] = self.count[cur as usize].wrapping_add(1);
        }
    }

    /// Whether one more update would wrap the root's count (see the module doc).
    fn full(&self) -> bool {
        self.count[self.root as usize] == u16::MAX
    }

    fn swap(&mut self, a: u16, b: u16) {
        let (au, bu) = (a as usize, b as usize);
        self.count.swap(au, bu);
        for (node, new_parent) in [(au, b), (bu, a)] {
            let child = self.link[node];
            self.parent[child as usize] = new_parent;
            if child < self.node_count {
                self.parent[child as usize + 1] = new_parent;
            }
        }
        self.link.swap(au, bu);
    }
}

fn offset_modifiers(offset: u32) -> (u32, u32) {
    match offset {
        0..0x20 => (1, 0),
        0x20..0x50 => (2, ((offset - 0x20) >> 4) + 1),
        0x50..0x90 => (3, ((offset - 0x50) >> 3) + 4),
        0x90..0xC0 => (4, ((offset - 0x90) >> 2) + 0x0C),
        0xC0..0xF0 => (5, ((offset - 0xC0) >> 1) + 0x18),
        _ => (6, offset - 0xC0),
    }
}

/// Decompresses a whole LZH stream. Like the game, decoding stops once every input bit has
/// been consumed; callers should truncate to the expected size when they know it.
///
/// A stream of compressed bits can expand about fifty-fold; for untrusted input, use
/// [`decompress_limited`].
pub fn decompress(data: &[u8]) -> Vec<u8> {
    decompress_limited(data, usize::MAX)
}

/// Like [`decompress`], but stops once `limit` bytes are out (the result is at most `limit`
/// bytes long).
pub fn decompress_limited(data: &[u8], limit: usize) -> Vec<u8> {
    let mut bits = BitReader { data, pos: 0 };
    let mut tree = AdaptiveHuffmanTree::new(TERMINALS);
    let mut window = [b' '; WINDOW];
    let mut w = 0usize;
    let mut out = Vec::with_capacity(data.len().saturating_mul(2).min(limit));
    fn put(c: u8, window: &mut [u8; WINDOW], w: &mut usize, out: &mut Vec<u8>) {
        window[*w] = c;
        *w = (*w + 1) & (WINDOW - 1);
        out.push(c);
    }
    while !bits.eos() && out.len() < limit && !tree.full() {
        let mut node = tree.root;
        while !tree.is_leaf(node) {
            node = tree.link[node as usize] + bits.bit() as u16;
        }
        let code = tree.link[node as usize] - tree.node_count;
        tree.update(code);
        if code < 256 {
            put(code as u8, &mut window, &mut w, &mut out);
        } else {
            let mut offset = bits.byte();
            let (extra, upper) = offset_modifiers(offset);
            for _ in 0..extra {
                offset = (offset << 1) | bits.bit();
            }
            let offset = ((upper << 6) | (offset & 0x3F)) as usize;
            let mut start = w.wrapping_sub(offset + 1) & (WINDOW - 1);
            for _ in 0..code - 253 {
                let c = window[start];
                put(c, &mut window, &mut w, &mut out);
                start = (start + 1) & (WINDOW - 1);
            }
        }
    }
    out.truncate(limit);
    out
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Encodes literal `codes` with the decoder's own adaptive tree, as a compressor would.
    pub(crate) fn encode(codes: &[u16]) -> Vec<u8> {
        let mut tree = AdaptiveHuffmanTree::new(TERMINALS);
        let mut bits = Vec::new();
        for &code in codes {
            let mut path = Vec::new();
            let mut node = tree.parent[(code + tree.node_count) as usize];
            if tree.full() {
                break;
            }
            while node != tree.root {
                let parent = tree.parent[node as usize];
                path.push((node - tree.link[parent as usize]) as u8);
                node = parent;
            }
            bits.extend(path.iter().rev());
            tree.update(code);
        }
        pack(&bits)
    }

    fn pack(bits: &[u8]) -> Vec<u8> {
        let mut out = vec![0u8; bits.len().div_ceil(8)];
        for (i, b) in bits.iter().enumerate() {
            out[i / 8] |= b << (7 - (i % 8));
        }
        out
    }

    #[test]
    fn literals_round_trip() {
        let text: Vec<u16> = b"The window starts filled with spaces."
            .iter()
            .map(|&b| b as u16)
            .collect();
        let data = encode(&text);
        let out = decompress(&data);
        assert_eq!(out[..text.len()], *b"The window starts filled with spaces.");
    }

    #[test]
    fn decoding_stops_before_the_counts_wrap() {
        // One more code would wrap the root's count, which used to index past the tree's
        // arrays (one literal about 66,000 times, about 8 KiB, panicked).
        let mut data = encode(&[b'A' as u16; 65_221]);
        data.extend([0x55; 64]);
        assert_eq!(decompress(&data), vec![b'A'; 65_221]);
    }

    #[test]
    fn the_limit_caps_the_output() {
        let data = encode(&[b'B' as u16; 5_000]);
        assert_eq!(decompress_limited(&data, 1_000), vec![b'B'; 1_000]);
        assert_eq!(decompress_limited(&data, 0), Vec::<u8>::new());
    }

    #[test]
    fn arbitrary_bytes_do_not_panic() {
        let mut x = 0x2545_F491u32;
        // The longer ones decode past 65,221 codes; a stream like these used to hang an update
        // after its counts wrapped.
        for len in [1usize, 7, 64, 4096, 65_536, 1 << 20, 2 << 20] {
            let data: Vec<u8> = (0..len)
                .map(|_| {
                    x ^= x << 13;
                    x ^= x >> 17;
                    x ^= x << 5;
                    x as u8 & if len > 65_536 { 0x3C } else { 0xFF }
                })
                .collect();
            decompress_limited(&data, 1 << 22);
        }
    }
}
