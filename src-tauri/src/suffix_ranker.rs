use std::collections::HashMap;

const BUILTIN_SUFFIXES: [&str; 20] = [
    "@qq.com",
    "@163.com",
    "@126.com",
    "@foxmail.com",
    "@139.com",
    "@189.cn",
    "@aliyun.com",
    "@gmail.com",
    "@outlook.com",
    "@hotmail.com",
    "@live.com",
    "@icloud.com",
    "@yahoo.com",
    "@proton.me",
    "@protonmail.com",
    "@aol.com",
    "@mail.com",
    "@gmx.com",
    "@naver.com",
    "@yahoo.co.jp",
];

#[derive(Debug, Clone)]
pub struct SuffixRanker {
    adoption_counts: HashMap<String, u32>,
}

impl Default for SuffixRanker {
    fn default() -> Self {
        Self::new()
    }
}

impl SuffixRanker {
    pub fn new() -> Self {
        Self {
            adoption_counts: HashMap::new(),
        }
    }

    /// Record one Tab adoption for a suffix. Both "@gmail.com" and
    /// "gmail.com" are accepted and normalized to lowercase with a leading @.
    pub fn record_tab_adoption(&mut self, suffix: &str) {
        let key = canonical_suffix(suffix);
        let count = self.adoption_counts.entry(key).or_insert(0);
        *count = count.saturating_add(1);
    }

    pub fn adoption_count(&self, suffix: &str) -> u32 {
        self.adoption_counts
            .get(&canonical_suffix(suffix))
            .copied()
            .unwrap_or(0)
    }

    pub fn match_suffixes(&self, typed_domain: &str) -> Vec<String> {
        let typed_domain_lower = typed_domain.to_ascii_lowercase();

        // A complete suffix is unambiguous and must be returned alone,
        // regardless of any local adoption counts.
        if let Some(exact) = BUILTIN_SUFFIXES.iter().copied().find(|suffix| {
            suffix_domain(suffix).eq_ignore_ascii_case(&typed_domain_lower)
        }) {
            return vec![exact.to_string()];
        }

        let mut ranked: Vec<RankedCandidate> = BUILTIN_SUFFIXES
            .iter()
            .copied()
            .enumerate()
            .filter_map(|(original_order, suffix)| {
                let domain = suffix_domain(suffix);
                let domain_lower = domain.to_ascii_lowercase();

                if !domain_lower.starts_with(&typed_domain_lower) {
                    return None;
                }

                Some(RankedCandidate {
                    suffix,
                    match_length: matching_prefix_length(domain, &typed_domain_lower),
                    adoption_count: self
                        .adoption_counts
                        .get(&canonical_suffix(suffix))
                        .copied()
                        .unwrap_or(0),
                    original_order,
                })
            })
            .collect();

        ranked.sort_by(|left, right| {
            right
                .match_length
                .cmp(&left.match_length)
                .then_with(|| right.adoption_count.cmp(&left.adoption_count))
                .then_with(|| left.original_order.cmp(&right.original_order))
        });

        ranked
            .into_iter()
            .map(|candidate| candidate.suffix.to_string())
            .collect()
    }
}

/// Stateless convenience function using built-in commonness order and no
/// locally recorded adoptions.
pub fn match_suffixes(typed_domain: &str) -> Vec<String> {
    SuffixRanker::new().match_suffixes(typed_domain)
}

#[derive(Debug)]
struct RankedCandidate {
    suffix: &'static str,
    match_length: usize,
    adoption_count: u32,
    original_order: usize,
}

fn suffix_domain(suffix: &str) -> &str {
    suffix.strip_prefix('@').unwrap_or(suffix)
}

fn canonical_suffix(suffix: &str) -> String {
    let trimmed = suffix.trim();
    let lower = trimmed.to_ascii_lowercase();

    if lower.starts_with('@') {
        lower
    } else {
        format!("@{lower}")
    }
}

fn matching_prefix_length(domain: &str, typed_domain_lower: &str) -> usize {
    domain
        .bytes()
        .zip(typed_domain_lower.bytes())
        .take_while(|(domain_byte, typed_byte)| {
            domain_byte.eq_ignore_ascii_case(typed_byte)
        })
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_input_returns_every_suffix_in_builtin_order() {
        let suffixes = match_suffixes("");

        assert_eq!(suffixes, BUILTIN_SUFFIXES);
    }

    #[test]
    fn single_character_prefix_filters_while_preserving_table_order() {
        assert_eq!(
            match_suffixes("g"),
            vec!["@gmail.com".to_string(), "@gmx.com".to_string()]
        );

        assert_eq!(
            match_suffixes("1"),
            vec![
                "@163.com".to_string(),
                "@126.com".to_string(),
                "@139.com".to_string(),
                "@189.cn".to_string(),
            ]
        );
    }

    #[test]
    fn complete_suffix_returns_only_that_suffix() {
        assert_eq!(match_suffixes("qq.com"), vec!["@qq.com".to_string()]);
        assert_eq!(match_suffixes("QQ.COM"), vec!["@qq.com".to_string()]);
        assert_eq!(
            match_suffixes("yahoo.co.jp"),
            vec!["@yahoo.co.jp".to_string()]
        );
    }

    #[test]
    fn matching_is_ascii_case_insensitive() {
        assert_eq!(
            match_suffixes("OuTlOoK.CoM"),
            vec!["@outlook.com".to_string()]
        );

        assert_eq!(
            match_suffixes("PrO"),
            vec!["@proton.me".to_string(), "@protonmail.com".to_string()]
        );
    }

    #[test]
    fn local_adoption_count_breaks_equal_match_length_ties() {
        let mut ranker = SuffixRanker::new();

        ranker.record_tab_adoption("@gmx.com");
        assert_eq!(
            ranker.match_suffixes("g"),
            vec!["@gmx.com".to_string(), "@gmail.com".to_string()]
        );
        assert_eq!(ranker.adoption_count("gmx.com"), 1);

        ranker.record_tab_adoption("@GMAIL.COM");
        ranker.record_tab_adoption("gmail.com");
        assert_eq!(ranker.adoption_count("@gmail.com"), 2);
        assert_eq!(
            ranker.match_suffixes("g"),
            vec!["@gmail.com".to_string(), "@gmx.com".to_string()]
        );
    }
}
