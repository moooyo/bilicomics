use std::{
    ops::{Deref, DerefMut},
    sync::OnceLock,
};

pub use kindle_ime::{Candidate, Dictionary, InputIntent, InputLanguage};

const DEFAULT_PAGE_SIZE: usize = 6;

pub fn bundled_dictionary() -> &'static Dictionary {
    static DICTIONARY: OnceLock<Dictionary> = OnceLock::new();
    DICTIONARY.get_or_init(|| {
        let mut owned_paths: Vec<std::path::PathBuf> = Vec::new();
        if let Some(env_path) =
            std::env::var_os("BILICOMICS_PINYIN_DICTIONARY").filter(|v| !v.is_empty())
        {
            owned_paths.push(std::path::PathBuf::from(env_path));
        }
        owned_paths.push(std::path::PathBuf::from(
            kindle_ime::DEFAULT_SHARED_DICTIONARY_PATH,
        ));
        if let Some(home) = std::env::var_os("BILICOMICS_HOME").filter(|v| !v.is_empty()) {
            owned_paths.push(
                std::path::PathBuf::from(home)
                    .join("assets")
                    .join("pinyin")
                    .join("dictionary.tsv"),
            );
        }
        if let Ok(exe) = std::env::current_exe()
            && let Some(app_dir) = exe.parent()
            && let Some(home_dir) = app_dir.parent()
        {
            owned_paths.push(
                home_dir
                    .join("assets")
                    .join("pinyin")
                    .join("dictionary.tsv"),
            );
        }
        owned_paths.push(
            std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("third_party")
                .join("kindle-dev-kit")
                .join("assets")
                .join("pinyin")
                .join("dictionary.tsv"),
        );

        let refs: Vec<&std::path::Path> = owned_paths.iter().map(|p| p.as_path()).collect();
        Dictionary::load_shared_or_embedded(&refs, None)
    })
}

/// BiliComics Pinyin soft-keyboard state backed by `kindle-ime`.
#[derive(Clone, Debug)]
pub struct PinyinInput {
    inner: kindle_ime::PinyinInput,
}

impl Default for PinyinInput {
    fn default() -> Self {
        Self {
            inner: kindle_ime::PinyinInput::default().with_page_size(DEFAULT_PAGE_SIZE),
        }
    }
}

impl Deref for PinyinInput {
    type Target = kindle_ime::PinyinInput;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl DerefMut for PinyinInput {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.inner
    }
}

impl PinyinInput {
    pub fn new(query: impl Into<String>) -> Self {
        Self {
            inner: kindle_ime::PinyinInput::new(query).with_page_size(DEFAULT_PAGE_SIZE),
        }
    }

    pub fn set_query(&mut self, value: impl Into<String>) {
        let value = value.into();
        self.inner.set_query(&value);
    }

    pub fn clear(&mut self) {
        self.inner.clear();
    }

    pub fn all_candidates(&self) -> Vec<Candidate> {
        let dict = bundled_dictionary();
        self.inner.all_candidates(dict)
    }

    pub fn candidates(&self) -> Vec<String> {
        let dict = bundled_dictionary();
        self.inner.candidates(dict)
    }

    pub fn candidate_page_count(&self) -> usize {
        let dict = bundled_dictionary();
        self.inner.candidate_page_count(dict)
    }

    pub fn candidate_limit(&self) -> usize {
        self.inner.page_size()
    }

    pub fn set_candidate_limit(&mut self, limit: usize) {
        let limit = limit.clamp(1, 7);
        if self.inner.page_size() != limit {
            self.inner.set_page_size(limit);
        }
    }

    pub fn choose(&mut self, text: &str) -> bool {
        self.inner.choose(text, bundled_dictionary())
    }

    pub fn commit_first(&mut self) {
        let _ = self.inner.commit_first(bundled_dictionary());
    }

    pub fn commit_raw(&mut self) {
        let raw = std::mem::take(&mut self.inner.composition);
        self.inner.query.push_str(&raw);
        self.inner.candidate_page = 0;
    }

    pub fn set_mode(&mut self, mode: &str) {
        self.commit_raw();
        self.inner.language = InputLanguage::from_mode(mode);
        self.inner.caps = false;
    }

    pub fn press(&mut self, key: &str) -> InputIntent {
        // Preserve BiliComics' raw-spelling commit behavior when switching input
        // modes or entering punctuation directly.
        if matches!(key, "language" | "numeric" | "numbers" | "period") {
            self.commit_raw();
        }
        self.inner.press(key, bundled_dictionary())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn type_pinyin(value: &str) -> PinyinInput {
        let mut input = PinyinInput::default();
        for character in value.chars() {
            input.press(&character.to_string());
        }
        input
    }

    #[test]
    fn bundled_dictionary_is_substantive_and_candidates_are_not_a_mock_table() {
        assert!(bundled_dictionary().key_count() > 10_000);
        for pinyin in ["zhongguo", "dushu", "tushuguan", "weixin", "shijie"] {
            let input = type_pinyin(pinyin);
            assert!(
                input.candidates().iter().any(|text| !text.is_ascii()),
                "{pinyin}"
            );
        }
    }

    #[test]
    fn choosing_a_candidate_preserves_a_continuous_unconverted_suffix() {
        let mut input = type_pinyin("zhongguoxyz");
        let candidate = input
            .all_candidates()
            .into_iter()
            .find(|candidate| candidate.consumed == 8 && !candidate.text.is_ascii())
            .expect("Leading dictionary phrase");
        assert!(input.choose(&candidate.text));
        assert_eq!(input.composition, "xyz");
        assert!(!input.query.is_empty());
    }

    #[test]
    fn backspace_removes_composition_before_committed_unicode() {
        let mut input = PinyinInput::new("\u{4e66}");
        input.press("a");
        input.press("backspace");
        assert_eq!(input.query, "\u{4e66}");
        assert!(input.composition.is_empty());
        input.press("backspace");
        assert!(input.query.is_empty());
    }

    #[test]
    fn english_numeric_and_caps_keys_have_real_effects() {
        let mut input = PinyinInput::default();
        input.press("language");
        input.press("shift");
        input.press("a");
        input.press("numeric");
        input.press("1");
        input.press("@");
        input.press("numeric");
        assert_eq!(input.language, InputLanguage::English);
        assert_eq!(input.query, "A1@");
    }

    #[test]
    fn submission_commits_candidates_and_retains_unknown_spelling() {
        let mut input = type_pinyin("zhongguo");
        assert_eq!(input.press("submit"), InputIntent::Submit);
        assert!(input.composition.is_empty());
        assert!(!input.query.is_ascii());
        let mut unknown = type_pinyin("qzxqzx");
        assert_eq!(unknown.press("submit"), InputIntent::Submit);
        assert!(!unknown.query.is_empty());
    }

    #[test]
    fn incomplete_syllables_produce_completion_candidates_and_can_page() {
        let mut input = type_pinyin("zhongg");
        assert!(
            input
                .candidates()
                .iter()
                .any(|candidate| !candidate.is_ascii())
        );
        input.set_query("");
        input.press("s");
        assert!(input.candidate_page_count() > 1);
        let first = input.candidates();
        input.press("candidate-next");
        assert_ne!(input.candidates(), first);
    }

    #[test]
    fn switching_language_or_leaving_composition_keeps_the_typed_spelling() {
        let mut input = type_pinyin("zhongguo");
        input.press("language");
        assert_eq!(input.query, "zhongguo");
        assert!(input.composition.is_empty());
        assert_eq!(input.language, InputLanguage::English);
        let mut punctuation = type_pinyin("dengta");
        punctuation.press("period");
        assert_eq!(punctuation.query, "dengta\u{3002}");
        let mut hidden = type_pinyin("shanhai");
        hidden.commit_raw();
        assert_eq!(hidden.query, "shanhai");
        assert!(hidden.composition.is_empty());
    }

    #[test]
    fn device_candidate_pages_are_reachable_without_committing_or_submitting() {
        for limit in [6, 7] {
            let mut input = type_pinyin("s");
            input.set_candidate_limit(limit);
            assert_eq!(input.candidates().len(), limit);
            assert!(input.candidate_page_count() > 1);
            let first = input.candidates();
            assert_eq!(input.press("candidate-next"), InputIntent::Changed);
            assert_ne!(input.candidates(), first);
            assert!(input.query.is_empty());
            assert_eq!(input.composition, "s");
            input.press("candidate-prev");
            assert_eq!(input.candidates(), first);
        }
    }
}
