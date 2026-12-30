//! Counts Tokens on this machine when the upstream has no endpoint for it.
use crate::{
    Protocol,
    endpoint::slot,
    protocol::ApiError,
    vocabulary::Vocabulary,
};
use serde_json::Value;
use std::{cmp::Reverse, collections::BinaryHeap, sync::LazyLock};

/// How o200k_base cuts a text before it looks for its words.
const PIECES: &str = concat!(
    r"[^\r\n\p{L}\p{N}]?[\p{Lu}\p{Lt}\p{Lm}\p{Lo}\p{M}]*[\p{Ll}\p{Lm}\p{Lo}\p{M}]+(?i:'s|'t|'re|'ve|'m|'ll|'d)?",
    r"|[^\r\n\p{L}\p{N}]?[\p{Lu}\p{Lt}\p{Lm}\p{Lo}\p{M}]+[\p{Ll}\p{Lm}\p{Lo}\p{M}]*(?i:'s|'t|'re|'ve|'m|'ll|'d)?",
    r"|\p{N}{1,3}| ?[^\s\p{L}\p{N}]+[\r\n/]*|\s*[\r\n]+|\s+(?!\S)|\s+",
);
static CUTS: LazyLock<Option<fancy_regex::Regex>> = LazyLock::new(|| fancy_regex::Regex::new(PIECES).ok());
/// Made by the build script.
static WORDS: LazyLock<Vocabulary> = LazyLock::new(|| Vocabulary::new(include_bytes!(concat!(env!("OUT_DIR"), "/o200k_base.bin"))));

/// How many Tokens a text has in o200k_base.
fn count(text: &str) -> Option<usize> {
    let cuts = CUTS.as_ref()?;
    let mut tokens = 0;
    let mut tail = text;
    while !tail.is_empty() {
        let mut n = tail.len().min(4096);
        while !tail.is_char_boundary(n) {
            n -= 1;
        }
        for piece in cuts.find_iter(&tail[..n]) {
            tokens += merged(piece.ok()?.as_str().as_bytes());
        }
        tail = &tail[n..];
    }
    Some(tokens)
}

/// What is left of a piece after joining neighbours, the lowest rank first and
/// the leftmost among equals. Every single byte is a word.
fn merged(piece: &[u8]) -> usize {
    const GONE: u32 = u32::MAX;
    if piece.len() < 2 || WORDS.rank(piece).is_some() {
        return 1;
    }
    struct Part {
        before: usize,
        end: usize,
        /// Of this part joined with the next one.
        rank: u32,
    }
    let mut parts: Vec<_> = (0..piece.len()).map(|i| Part { before: i.wrapping_sub(1), end: i + 1, rank: GONE }).collect();
    let mut open = BinaryHeap::with_capacity(piece.len());
    let judge = |parts: &mut [Part], open: &mut BinaryHeap<_>, at: usize| {
        let next = parts[at].end;
        let rank = parts.get(next).and_then(|p| WORDS.rank(&piece[at..p.end]));
        parts[at].rank = rank.unwrap_or(GONE);
        open.extend(rank.map(|r| Reverse((r, at))));
    };
    for at in 0..piece.len() {
        judge(&mut parts, &mut open, at);
    }
    let mut left = piece.len();
    while let Some(Reverse((rank, at))) = open.pop() {
        // Joining changed what this entry was about.
        if parts[at].rank != rank {
            continue;
        }
        let next = parts[at].end;
        let end = parts[next].end;
        parts[next].rank = GONE;
        parts[at].end = end;
        if let Some(after) = parts.get_mut(end) {
            after.before = at;
        }
        left -= 1;
        judge(&mut parts, &mut open, at);
        if at > 0 {
            let before = parts[at].before;
            judge(&mut parts, &mut open, before);
        }
    }
    left
}

pub(crate) async fn estimate(payload: Value, deadline: tokio::time::Instant) -> Result<usize, ApiError> {
    // Limit CPU work even if the client disconnects. The wire response
    // distinguishes this estimate from a native Anthropic token count.
    static LIMIT: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
    let busy = || ApiError::new(Protocol::Claude, 503, "overloaded_error", "Local token estimator unavailable");
    let slot = slot(&LIMIT, deadline).await.ok_or_else(busy)?;
    tokio::task::spawn_blocking(move || {
        let _slot = slot;
        let size = crate::gateway::json_size(&payload, 4 * 1024 * 1024).ok_or_else(|| {
            ApiError::new(Protocol::Claude, 413, "invalid_request_error", "Input too large for local estimation")
        })?;
        let mut bytes = Vec::with_capacity(size);
        serde_json::to_writer(&mut bytes, &payload).map_err(|_| busy())?;
        drop(payload);
        count(std::str::from_utf8(&bytes).map_err(|_| busy())?).ok_or_else(busy)
    })
    .await
    .map_err(|_| busy())?
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The same chunks counted by the library the vocabulary comes from.
    fn library(bpe: &tiktoken_rs::CoreBPE, text: &str) -> usize {
        let mut tail = text;
        let mut tokens = 0;
        while !tail.is_empty() {
            let mut n = tail.len().min(4096);
            while !tail.is_char_boundary(n) {
                n -= 1;
            }
            tokens += bpe.count_ordinary(&tail[..n]);
            tail = &tail[n..];
        }
        tokens
    }

    #[test]
    fn counts_like_the_library() {
        let bpe = tiktoken_rs::o200k_base().unwrap();
        for rank in 0..=199_997u32 {
            let word = bpe.decode_bytes(&[rank]).unwrap();
            assert_eq!(WORDS.rank(&word), Some(rank));
        }
        assert_eq!(WORDS.rank(b"no word is like this one"), None);
        let mut texts: Vec<String> = [
            "", " ", "a", "Hello, world", "it's we'LL  don't\r\n\r\n  x", "网关把不同供应商的模型接到同一个地址，给每个应用单独发密钥。",
            "مرحبا بالعالم", "नमस्ते दुनिया", "👩‍👩‍👧‍👦🇨🇳é e\u{301}", "1234567890 3.14159 0x7fff", "\u{0}\u{1}\u{7f}\u{feff}\u{fffd}",
        ]
        .map(String::from)
        .into();
        for one in ["a", " ", "\n", "=", "哈", "aB", "ab ", "\t ", "é", "0", "😀"] {
            texts.extend([1, 2, 99, 100, 101, 4095, 5000].map(|n| one.repeat(n)));
        }
        texts.extend(["src/token_count.rs", "src/gateway.rs", "Cargo.toml", "../../docs/usage.md", "../../docs/plugin-protocol.md", "../../apps/server/src/web/style.css"].map(|f| std::fs::read_to_string(f).unwrap()));
        // Mixed characters from a fixed sequence, so a failure can be repeated.
        let signs: Vec<char> = "abcXYZ 019  \n\r\t.,'\"{}[]:/\\_-=<>é中文字ー한글яЖ😀\u{301}".chars().collect();
        let mut seed = 1u64;
        for length in 0..400 {
            let mut text = String::new();
            for _ in 0..length {
                seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
                text.push(signs[(seed >> 33) as usize % signs.len()]);
            }
            texts.push(text);
        }
        for text in texts {
            assert_eq!(count(&text), Some(library(&bpe, &text)), "{:?}", text.chars().take(80).collect::<String>());
        }
    }

    /// `cargo test --release -p kurouter-core speed -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn speed() {
        let text = std::fs::read_to_string("../../docs/plugin-protocol.md").unwrap().repeat(40);
        let bpe = tiktoken_rs::o200k_base().unwrap();
        let begun = std::time::Instant::now();
        let ours = count(&text).unwrap();
        let first = begun.elapsed();
        let begun = std::time::Instant::now();
        assert_eq!(library(&bpe, &text), ours);
        println!("{} KiB, {ours} tokens: {first:?}, library {:?}", text.len() >> 10, begun.elapsed());
    }
}
