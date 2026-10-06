pub mod db;
pub mod fs;
pub mod id;
pub mod walk;

/// Parses a size like `4096`, `4K`, `64K`, `1M`, `1G`.
/// Suffixes are binary (1K == 1024); case does not matter.
///
/// The one implementation behind the family's size flags (`fsparse
/// --min-hole-size`, `fsdedup --block-size/--min-match`, `fsoptimize`'s
/// passthroughs): the tools must speak the same language.
pub fn parse_size(s: &str) -> Result<u64, String> {
    let t = s.trim();
    let last = t.chars().last().ok_or_else(|| "empty size".to_string())?;
    let (digits, mult) = match last.to_ascii_uppercase() {
        'K' => (&t[..t.len() - 1], 1024u64),
        'M' => (&t[..t.len() - 1], 1024 * 1024),
        'G' => (&t[..t.len() - 1], 1024 * 1024 * 1024),
        _ => (t, 1),
    };
    digits
        .trim()
        .parse::<u64>()
        .map_err(|e| format!("invalid size {s:?}: {e}"))?
        .checked_mul(mult)
        .ok_or_else(|| format!("size {s:?} overflows"))
}
