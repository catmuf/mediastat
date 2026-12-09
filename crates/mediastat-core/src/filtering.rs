use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};

use crate::i18n::t;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum SizeComparison {
    #[default]
    Ignore,
    GreaterThan,
    LessThan,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum AgeComparison {
    #[default]
    Ignore,
    OlderThanDays,
    NewerThanDays,
}

/// Which file timestamp an age filter (`Older than >` / `Newer than <`) evaluates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum DateFilterField {
    #[default]
    Modified,
    Created,
    Either,
}

impl DateFilterField {
    pub const ALL: [Self; 3] = [Self::Modified, Self::Created, Self::Either];

    pub fn label(self) -> &'static str {
        match self {
            Self::Modified => t("Modificado", "Modified"),
            Self::Created => t("Creado", "Created"),
            Self::Either => t("Cualquiera (Modif./Creado)", "Either (Mod./Created)"),
        }
    }

    pub fn short_label(self) -> &'static str {
        match self {
            Self::Modified => t("Modif.", "Mod."),
            Self::Created => t("Creado", "Created"),
            Self::Either => t("Modif./Creado", "Mod./Created"),
        }
    }

    /// Evaluate optional `older_cut` (`ts <= older_cut`) and `newer_cut` (`ts >= newer_cut`) bounds
    /// against `mtime` and `ctime`.
    #[inline]
    pub fn matches_bounds(
        self,
        older_cut: Option<i64>,
        newer_cut: Option<i64>,
        mtime: i64,
        ctime: i64,
    ) -> bool {
        if older_cut.is_none() && newer_cut.is_none() {
            return true;
        }
        let check_ts = |ts: i64| -> bool {
            if ts <= 0 {
                return false;
            }
            if let Some(cut) = older_cut {
                if ts > cut {
                    return false;
                }
            }
            if let Some(cut) = newer_cut {
                if ts < cut {
                    return false;
                }
            }
            true
        };
        match self {
            Self::Modified => check_ts(mtime),
            Self::Created => check_ts(ctime),
            Self::Either => check_ts(mtime) || check_ts(ctime),
        }
    }
}

/// WinDirStat 2.10-compatible pre-scan & live filtering configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FilterConfig {
    /// Use regular expressions instead of simple wildcard globs (`*`, `?`).
    pub use_regex: bool,
    /// Directory patterns to exclude (one per line or semicolon-separated).
    pub exclude_dirs: String,
    /// File patterns to exclude.
    pub exclude_files: String,
    /// Optional include-only directory patterns (empty = include all).
    pub include_dirs: String,
    /// Optional include-only file patterns (empty = include all).
    pub include_files: String,
    /// Optional file size filter.
    pub size_cmp: SizeComparison,
    pub size_bytes: u64,
    /// Optional file age filter.
    pub age_cmp: AgeComparison,
    pub age_days: u32,
    /// Which timestamp (`Modified`, `Created`, or `Either`) the age filter evaluates.
    #[serde(default)]
    pub age_field: DateFilterField,
    /// Skip reading content of OneDrive/Azure File Sync cloud-only offline files (Anti-Hydration).
    pub protect_cloud_offline_files: bool,
}

impl Default for FilterConfig {
    fn default() -> Self {
        Self {
            use_regex: false,
            exclude_dirs: "$RECYCLE.BIN\nSystem Volume Information".to_string(),
            exclude_files: String::new(),
            include_dirs: String::new(),
            include_files: String::new(),
            size_cmp: SizeComparison::Ignore,
            size_bytes: 0,
            age_cmp: AgeComparison::Ignore,
            age_days: 0,
            age_field: DateFilterField::Modified,
            protect_cloud_offline_files: true,
        }
    }
}

/// Pre-compiled, thread-safe filter matcher used during multithreaded scanning.
#[derive(Debug, Clone, Default)]
pub struct CompiledFilters {
    pub exclude_dirs: Vec<Regex>,
    pub exclude_files: Vec<Regex>,
    pub include_dirs: Vec<Regex>,
    pub include_files: Vec<Regex>,
    pub size_cmp: SizeComparison,
    pub size_bytes: u64,
    pub age_cmp: AgeComparison,
    pub age_field: DateFilterField,
    pub age_cutoff_unix: Option<i64>,
    pub protect_cloud_offline_files: bool,
}

impl CompiledFilters {
    pub fn compile(cfg: &FilterConfig, extra_excluded_dirs: &[String]) -> Result<Self, String> {
        let mut exclude_dirs = compile_list(&cfg.exclude_dirs, cfg.use_regex)?;
        for extra in extra_excluded_dirs {
            let trimmed = extra.trim();
            if !trimmed.is_empty() {
                exclude_dirs.push(compile_single(trimmed, false)?);
            }
        }
        let exclude_files = compile_list(&cfg.exclude_files, cfg.use_regex)?;
        let include_dirs = compile_list(&cfg.include_dirs, cfg.use_regex)?;
        let include_files = compile_list(&cfg.include_files, cfg.use_regex)?;

        let age_cutoff_unix = match cfg.age_cmp {
            AgeComparison::Ignore => None,
            AgeComparison::OlderThanDays | AgeComparison::NewerThanDays => {
                let now = chrono::Utc::now().timestamp();
                Some(now.saturating_sub(cfg.age_days as i64 * 86_400))
            }
        };

        Ok(Self {
            exclude_dirs,
            exclude_files,
            include_dirs,
            include_files,
            size_cmp: cfg.size_cmp,
            size_bytes: cfg.size_bytes,
            age_cmp: cfg.age_cmp,
            age_field: cfg.age_field,
            age_cutoff_unix,
            protect_cloud_offline_files: cfg.protect_cloud_offline_files,
        })
    }

    /// Fast check: whether any directory exclusion regex is configured.
    #[inline]
    pub fn has_dir_filters(&self) -> bool {
        !self.exclude_dirs.is_empty()
    }

    /// Fast check: whether any file path/name regex filter is configured.
    #[inline]
    pub fn has_file_path_filters(&self) -> bool {
        !self.exclude_files.is_empty()
            || !self.include_files.is_empty()
            || !self.include_dirs.is_empty()
    }

    /// Fast check: whether any file filter (path, size, or age) is active.
    #[inline]
    pub fn has_any_file_filters(&self) -> bool {
        self.has_file_path_filters()
            || self.size_cmp != SizeComparison::Ignore
            || self.age_cutoff_unix.is_some()
    }

    /// Returns `true` if a directory should be skipped during traversal.
    pub fn is_dir_excluded(&self, dir_name: &str, full_path: &str) -> bool {
        self.exclude_dirs
            .iter()
            .any(|re| re.is_match(dir_name) || re.is_match(full_path))
    }

    /// Returns `true` if a file should be excluded from the scan tree.
    pub fn is_file_excluded(
        &self,
        file_name: &str,
        full_path: &str,
        logical_size: u64,
        mtime_secs: i64,
        ctime_secs: i64,
    ) -> bool {
        if self
            .exclude_files
            .iter()
            .any(|re| re.is_match(file_name) || re.is_match(full_path))
        {
            return true;
        }
        if !self.include_files.is_empty()
            && !self
                .include_files
                .iter()
                .any(|re| re.is_match(file_name) || re.is_match(full_path))
        {
            return true;
        }
        if !self.include_dirs.is_empty()
            && !self.include_dirs.iter().any(|re| re.is_match(full_path))
        {
            return true;
        }
        match self.size_cmp {
            SizeComparison::Ignore => {}
            SizeComparison::GreaterThan => {
                if logical_size <= self.size_bytes {
                    return true;
                }
            }
            SizeComparison::LessThan => {
                if logical_size >= self.size_bytes {
                    return true;
                }
            }
        }
        if let Some(cutoff) = self.age_cutoff_unix {
            let (older_cut, newer_cut) = match self.age_cmp {
                AgeComparison::OlderThanDays => (Some(cutoff), None),
                AgeComparison::NewerThanDays => (None, Some(cutoff)),
                AgeComparison::Ignore => (None, None),
            };
            let has_relevant_ts = match self.age_field {
                DateFilterField::Modified => mtime_secs > 0,
                DateFilterField::Created => ctime_secs > 0,
                DateFilterField::Either => mtime_secs > 0 || ctime_secs > 0,
            };
            if has_relevant_ts
                && !self
                    .age_field
                    .matches_bounds(older_cut, newer_cut, mtime_secs, ctime_secs)
            {
                return true;
            }
        }
        false
    }
}

fn compile_list(raw: &str, use_regex: bool) -> Result<Vec<Regex>, String> {
    let mut out = Vec::new();
    for line in raw.split(['\n', ';']) {
        let pat = line.trim();
        if pat.is_empty() {
            continue;
        }
        out.push(compile_single(pat, use_regex)?);
    }
    Ok(out)
}

pub fn compile_single(pattern: &str, use_regex: bool) -> Result<Regex, String> {
    let regex_str = if use_regex {
        pattern.to_string()
    } else {
        glob_to_regex(pattern)
    };
    RegexBuilder::new(&regex_str)
        .case_insensitive(true)
        .build()
        .map_err(|e| format!("Patrón inválido '{pattern}': {e}"))
}

/// Convert a simple wildcard glob (`*`, `?`) into an anchored regex.
pub fn glob_to_regex(glob: &str) -> String {
    let mut out = String::with_capacity(glob.len() + 8);
    out.push('^');
    for ch in glob.chars() {
        match ch {
            '*' => out.push_str(".*"),
            '?' => out.push('.'),
            '.' | '+' | '(' | ')' | '|' | '^' | '$' | '{' | '}' | '[' | ']' | '\\' => {
                out.push('\\');
                out.push(ch);
            }
            c => out.push(c),
        }
    }
    out.push('$');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_glob_and_regex_filtering() {
        let cfg = FilterConfig {
            use_regex: false,
            exclude_dirs: "$RECYCLE.BIN\nnode_modules".into(),
            exclude_files: "*.tmp;*.bak".into(),
            size_cmp: SizeComparison::GreaterThan,
            size_bytes: 1000,
            ..Default::default()
        };
        let f = CompiledFilters::compile(&cfg, &[]).unwrap();
        assert!(f.is_dir_excluded("node_modules", r"C:\proj\node_modules"));
        assert!(!f.is_dir_excluded("src", r"C:\proj\src"));
        assert!(f.is_file_excluded("cache.tmp", r"C:\cache.tmp", 5000, 0, 0));
        assert!(f.is_file_excluded("small.jpg", r"C:\small.jpg", 500, 0, 0));
        assert!(!f.is_file_excluded("big.jpg", r"C:\big.jpg", 5000, 0, 0));

        // Age filtering by Created vs Modified vs Either
        let now = chrono::Utc::now().timestamp();
        let old_ts = now - 20 * 86_400;
        let fresh_ts = now - 86_400;
        let cfg_created = FilterConfig {
            age_cmp: AgeComparison::NewerThanDays,
            age_days: 3,
            age_field: DateFilterField::Created,
            ..Default::default()
        };
        let fc = CompiledFilters::compile(&cfg_created, &[]).unwrap();
        // Modified today, created 20 days ago -> excluded when filtering by Created
        assert!(fc.is_file_excluded("a.pdf", r"C:\a.pdf", 100, fresh_ts, old_ts));
        // Modified 20 days ago, created yesterday -> kept when filtering by Created
        assert!(!fc.is_file_excluded("b.pdf", r"C:\b.pdf", 100, old_ts, fresh_ts));

        let cfg_either = FilterConfig {
            age_cmp: AgeComparison::NewerThanDays,
            age_days: 3,
            age_field: DateFilterField::Either,
            ..Default::default()
        };
        let fe = CompiledFilters::compile(&cfg_either, &[]).unwrap();
        assert!(!fe.is_file_excluded("a.pdf", r"C:\a.pdf", 100, fresh_ts, old_ts));
        assert!(!fe.is_file_excluded("b.pdf", r"C:\b.pdf", 100, old_ts, fresh_ts));
        assert!(fe.is_file_excluded("c.pdf", r"C:\c.pdf", 100, old_ts, old_ts));
    }
}
