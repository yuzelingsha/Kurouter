//! The words of a tokenizer as one block of bytes. It is a part of the program
//! file, so the system loads what is read and can drop it again. A map of the
//! same words takes about 40 MB while it is in use.
//!
//! The build script lays the block out with this module, see `build.rs`.

/// Slots of the hash table. A power of two, about three quarters are taken.
const SLOTS: usize = 1 << 18;
/// The low bits of a slot hold the rank, the others a part of the hash.
const RANK: u32 = SLOTS as u32 - 1;
const EMPTY: u32 = u32::MAX;

fn hash(word: &[u8]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for b in word {
        h = (h ^ u64::from(*b)).wrapping_mul(0x100_0000_01b3);
    }
    (h ^ (h >> 32)).wrapping_mul(0x9e37_79b9_7f4a_7c15)
}
/// Where to look first, and what the slot has to carry besides the rank.
fn place(word: &[u8]) -> (usize, u32) {
    let h = hash(word);
    ((h >> 46) as usize, h as u32 & !RANK)
}

/// The slots, then where each word ends, then the words.
#[allow(dead_code)] // The build script writes, the program reads.
pub fn lay_out(words: &[Vec<u8>]) -> Vec<u8> {
    assert!(words.len() < SLOTS - 1, "too many words");
    let mut slots = vec![EMPTY; SLOTS];
    let mut ends = Vec::with_capacity(words.len());
    let mut text = Vec::new();
    for (rank, word) in words.iter().enumerate() {
        let (mut at, mark) = place(word);
        while slots[at] != EMPTY {
            at = (at + 1) % SLOTS;
        }
        slots[at] = mark | rank as u32;
        text.extend(word);
        ends.push(text.len() as u32);
    }
    let count = words.len() as u32;
    let numbers = std::iter::once(count).chain(slots).chain(ends);
    numbers.flat_map(u32::to_le_bytes).chain(text).collect()
}

#[allow(dead_code)]
#[derive(Clone, Copy)]
pub struct Vocabulary {
    slots: &'static [u8],
    ends: &'static [u8],
    text: &'static [u8],
}

#[allow(dead_code)]
impl Vocabulary {
    pub fn new(block: &'static [u8]) -> Self {
        let count = number(block, 0) as usize;
        let (slots, rest) = block[4..].split_at(SLOTS * 4);
        let (ends, text) = rest.split_at(count * 4);
        Self { slots, ends, text }
    }

    /// The rank of a word, low ranks are merged first.
    pub fn rank(&self, word: &[u8]) -> Option<u32> {
        let (mut at, mark) = place(word);
        loop {
            let slot = number(self.slots, at);
            if slot == EMPTY {
                return None;
            }
            let rank = slot & RANK;
            if slot & !RANK == mark && self.word(rank as usize) == word {
                return Some(rank);
            }
            at = (at + 1) % SLOTS;
        }
    }

    fn word(&self, rank: usize) -> &[u8] {
        let start = if rank == 0 { 0 } else { number(self.ends, rank - 1) as usize };
        &self.text[start..number(self.ends, rank) as usize]
    }
}

fn number(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at * 4..][..4].try_into().unwrap())
}
