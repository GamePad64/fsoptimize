use std::path::PathBuf;

pub const DEFAULT_BLOCK_SIZE: u32 = 4096;
pub const DEFAULT_ANCHOR_RATE: u32 = 32;
pub const DEFAULT_MIN_MATCH: u64 = 65536;

#[derive(Debug, Clone)]
pub struct Config {
    pub roots: Vec<PathBuf>,
    pub dry_run: bool,
    pub jobs: usize,
    pub block_size: u32,
    pub anchor_rate: u32,
    pub min_match: u64,
    pub excludes: Vec<String>,
    pub one_file_system: bool,
    pub strict: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConfigError {
    #[error("--anchor-rate must be a power of two, got {0}")]
    AnchorRateNotPowerOfTwo(u32),
    #[error("--block-size must be a power of two, got {0}")]
    BlockSizeNotPowerOfTwo(u32),
    #[error("--min-match ({min_match}) must be at least --block-size ({block_size})")]
    MinMatchTooSmall { min_match: u64, block_size: u32 },
    #[error("--block-size ({block_size}) must be a multiple of the filesystem block size ({fs_block_size})")]
    BlockSizeNotMultipleOfFsBlock { block_size: u32, fs_block_size: u32 },
    #[error("no paths given")]
    NoRoots,
}

impl Config {
    /// Маска контентного фильтра якорей. Требует, чтобы `anchor_rate` была степенью двойки.
    pub fn anchor_mask(&self) -> u64 {
        (self.anchor_rate as u64).saturating_sub(1)
    }

    /// Блок попадает в индекс, если его хеш проходит фильтр.
    pub fn is_anchor(&self, hash: u64) -> bool {
        hash & self.anchor_mask() == 0
    }

    /// Проверки, не требующие доступа к файловой системе.
    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.roots.is_empty() {
            return Err(ConfigError::NoRoots);
        }
        if !self.anchor_rate.is_power_of_two() {
            return Err(ConfigError::AnchorRateNotPowerOfTwo(self.anchor_rate));
        }
        if !self.block_size.is_power_of_two() {
            return Err(ConfigError::BlockSizeNotPowerOfTwo(self.block_size));
        }
        if self.min_match < self.block_size as u64 {
            return Err(ConfigError::MinMatchTooSmall {
                min_match: self.min_match,
                block_size: self.block_size,
            });
        }
        Ok(())
    }

    /// Проверка, выполнимая только после пробы возможностей ФС.
    pub fn validate_against_fs(&self, fs_block_size: u32) -> Result<(), ConfigError> {
        if fs_block_size == 0 || !self.block_size.is_multiple_of(fs_block_size) {
            return Err(ConfigError::BlockSizeNotMultipleOfFsBlock {
                block_size: self.block_size,
                fs_block_size,
            });
        }
        Ok(())
    }
}

/// Разбирает размер вида `4096`, `4K`, `64K`, `1M`, `1G`.
/// Суффиксы двоичные (1K == 1024), регистр не важен.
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn cfg() -> Config {
        Config {
            roots: vec![PathBuf::from("/tmp")],
            dry_run: false,
            jobs: 4,
            block_size: DEFAULT_BLOCK_SIZE,
            anchor_rate: DEFAULT_ANCHOR_RATE,
            min_match: DEFAULT_MIN_MATCH,
            excludes: vec![],
            one_file_system: false,
            strict: false,
        }
    }

    #[test]
    fn defaults_are_valid() {
        assert_eq!(cfg().validate(), Ok(()));
    }

    #[test]
    fn anchor_rate_must_be_power_of_two() {
        let mut c = cfg();
        c.anchor_rate = 30;
        assert_eq!(c.validate(), Err(ConfigError::AnchorRateNotPowerOfTwo(30)));
    }

    #[test]
    fn anchor_rate_one_means_index_everything() {
        let mut c = cfg();
        c.anchor_rate = 1;
        assert_eq!(c.validate(), Ok(()));
        assert_eq!(c.anchor_mask(), 0);
    }

    #[test]
    fn anchor_rate_zero_is_rejected() {
        let mut c = cfg();
        c.anchor_rate = 0;
        assert_eq!(c.validate(), Err(ConfigError::AnchorRateNotPowerOfTwo(0)));
    }

    #[test]
    fn block_size_must_be_power_of_two() {
        let mut c = cfg();
        c.block_size = 5000;
        assert_eq!(c.validate(), Err(ConfigError::BlockSizeNotPowerOfTwo(5000)));
    }

    #[test]
    fn min_match_below_block_size_is_rejected() {
        let mut c = cfg();
        c.min_match = 1024;
        assert_eq!(
            c.validate(),
            Err(ConfigError::MinMatchTooSmall {
                min_match: 1024,
                block_size: 4096
            })
        );
    }

    #[test]
    fn empty_roots_are_rejected() {
        let mut c = cfg();
        c.roots.clear();
        assert_eq!(c.validate(), Err(ConfigError::NoRoots));
    }

    #[test]
    fn block_size_must_be_multiple_of_fs_block_size() {
        let c = cfg();
        assert_eq!(c.validate_against_fs(4096), Ok(()));
        assert_eq!(
            c.validate_against_fs(65536),
            Err(ConfigError::BlockSizeNotMultipleOfFsBlock {
                block_size: 4096,
                fs_block_size: 65536
            })
        );
    }

    #[test]
    fn anchor_mask_matches_rate() {
        let mut c = cfg();
        c.anchor_rate = 32;
        assert_eq!(c.anchor_mask(), 31);
        assert!(c.is_anchor(0));
        assert!(c.is_anchor(64));
        assert!(!c.is_anchor(1));
    }

    #[test]
    fn plain_numbers_parse_as_bytes() {
        assert_eq!(parse_size("4096"), Ok(4096));
        assert_eq!(parse_size(" 512 "), Ok(512));
    }

    #[test]
    fn suffixes_are_binary_and_case_insensitive() {
        assert_eq!(parse_size("4K"), Ok(4096));
        assert_eq!(parse_size("4k"), Ok(4096));
        assert_eq!(parse_size("64K"), Ok(65536));
        assert_eq!(parse_size("1M"), Ok(1024 * 1024));
        assert_eq!(parse_size("1G"), Ok(1024 * 1024 * 1024));
    }

    #[test]
    fn garbage_is_rejected() {
        assert!(parse_size("").is_err());
        assert!(parse_size("abc").is_err());
        assert!(parse_size("4X").is_err());
        assert!(parse_size("-1").is_err());
    }
}
