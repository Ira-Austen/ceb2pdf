//! Cross-platform system CJK font resolver backed by `fontique` for `hayro`.
//!
//! Maps Founder CEB / CEBX non-embedded Chinese font names (FangSong, SimSun,
//! FZXiaoBiaoSong, SimHei, KaiTi, Microsoft YaHei, etc.) and Adobe CJK
//! `CharacterCollection` fallbacks to installed OS fonts without requiring any
//! bundled multi-megabyte CJK fonts or compile-time `fontconfig-dev`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, RwLock};

use fontique::{
    Attributes, Collection, CollectionOptions, FamilyId, FontStyle, FontWeight, SourceCache,
};
use hayro::hayro_interpret::hayro_cmap::CidFamily;
use hayro::hayro_interpret::{
    InterpreterSettings,
    font::{FallbackFontQuery, FontData, FontQuery},
};

type FontCacheKey = ([Option<String>; 3], u8, bool, bool);

struct FontiqueInner {
    collection: Collection,
    source_cache: SourceCache,
}

impl FontiqueInner {
    fn new() -> Self {
        let mut collection = Collection::new(CollectionOptions {
            shared: false,
            system_fonts: true,
        });
        collection.load_system_fonts();
        Self {
            collection,
            source_cache: SourceCache::new_shared(),
        }
    }

    fn resolve_from_families(
        &mut self,
        families: &[&str],
        is_bold: bool,
        is_italic: bool,
    ) -> Option<(FontData, u32)> {
        let ids: Vec<FamilyId> = families
            .iter()
            .filter_map(|name| self.collection.family_id(name))
            .collect();
        if ids.is_empty() {
            return None;
        }
        let mut query = self.collection.query(&mut self.source_cache);
        query.set_families(ids.iter().copied());
        query.set_attributes(Attributes {
            width: fontique::FontWidth::NORMAL,
            style: if is_italic {
                FontStyle::Italic
            } else {
                FontStyle::Normal
            },
            weight: if is_bold {
                FontWeight::BOLD
            } else {
                FontWeight::NORMAL
            },
        });

        let mut found: Option<(FontData, u32)> = None;
        query.matches_with(|font| {
            let data: FontData = Arc::new(font.blob.clone());
            found = Some((data, font.index));
            fontique::QueryStatus::Stop
        });
        found
    }
}

struct FontStore {
    /// Readers share this cache without locking the font collection.
    resolved_cache: RwLock<HashMap<FontCacheKey, Option<(FontData, u32)>>>,
    inner: Mutex<FontiqueInner>,
}

impl FontStore {
    fn new() -> Self {
        Self {
            resolved_cache: RwLock::new(HashMap::new()),
            inner: Mutex::new(FontiqueInner::new()),
        }
    }

    fn get_cached(&self, key: &FontCacheKey) -> Option<Option<(FontData, u32)>> {
        self.resolved_cache
            .read()
            .ok()
            .and_then(|map| map.get(key).cloned())
    }

    fn insert_cached(&self, key: FontCacheKey, val: Option<(FontData, u32)>) {
        if let Ok(mut map) = self.resolved_cache.write() {
            if map.len() >= 512 {
                map.clear();
            }
            map.insert(key, val);
        }
    }

    fn resolve_from_families(
        &self,
        families: &[&str],
        is_bold: bool,
        is_italic: bool,
    ) -> Option<(FontData, u32)> {
        self.inner
            .lock()
            .ok()
            .and_then(|mut inner| inner.resolve_from_families(families, is_bold, is_italic))
    }
}

fn global_font_store() -> &'static FontStore {
    static STORE: OnceLock<FontStore> = OnceLock::new();
    STORE.get_or_init(FontStore::new)
}

fn cid_family_tag(cid: Option<&CidFamily>) -> u8 {
    match cid {
        None => 0,
        Some(CidFamily::AdobeGB1) => 1,
        Some(CidFamily::AdobeCNS1) => 2,
        Some(CidFamily::AdobeJapan1) => 3,
        Some(CidFamily::AdobeKorea1) => 4,
        Some(CidFamily::AdobeIdentity) => 5,
        Some(CidFamily::Custom { .. }) => 6,
    }
}

const FALLBACK_FANGSONG: &[&str] = &[
    "FangSong",
    "仿宋",
    "FangSong_GB2312",
    "仿宋_GB2312",
    "FZFangSong-Z02S",
    "FZFangSong-Z02",
    "STFangsong",
    "华文仿宋",
    "Noto Serif CJK SC",
    "Source Han Serif SC",
    "AR PL UMing CN",
    "SimSun",
    "宋体",
    "Songti SC",
];

const FALLBACK_BIAOSONG: &[&str] = &[
    "FZXiaoBiaoSong-B05S",
    "方正小标宋简体",
    "方正小标宋_GBK",
    "FZDaBiaoSong-B06S",
    "SimSun",
    "宋体",
    "NSimSun",
    "Songti SC",
    "Noto Serif CJK SC",
    "Source Han Serif SC",
    "AR PL UMing CN",
];

const FALLBACK_SONGTI: &[&str] = &[
    "SimSun",
    "宋体",
    "NSimSun",
    "新宋体",
    "FZShuSong-Z01S",
    "Songti SC",
    "STSong",
    "华文宋体",
    "Noto Serif CJK SC",
    "Source Han Serif SC",
    "AR PL UMing CN",
];

const FALLBACK_HEITI: &[&str] = &[
    "SimHei",
    "黑体",
    "Microsoft YaHei",
    "微软雅黑",
    "Microsoft YaHei UI",
    "PingFang SC",
    "Heiti SC",
    "STHeiti",
    "华文黑体",
    "FZHei-B01S",
    "Noto Sans CJK SC",
    "Source Han Sans SC",
    "WenQuanYi Zen Hei",
    "WenQuanYi Micro Hei",
    "Droid Sans Fallback",
];

const FALLBACK_YAHEI: &[&str] = &[
    "Microsoft YaHei",
    "微软雅黑",
    "Microsoft YaHei UI",
    "PingFang SC",
    "Noto Sans CJK SC",
    "Source Han Sans SC",
    "SimHei",
    "黑体",
    "WenQuanYi Zen Hei",
    "WenQuanYi Micro Hei",
    "Droid Sans Fallback",
];

const FALLBACK_KAITI: &[&str] = &[
    "KaiTi",
    "楷体",
    "KaiTi_GB2312",
    "楷体_GB2312",
    "FZKai-Z03S",
    "STKaiti",
    "华文楷体",
    "Kaiti SC",
    "AR PL UKai CN",
    "Noto Serif CJK SC",
    "SimSun",
];

const FALLBACK_GENERIC_GB: &[&str] = &[
    "SimSun",
    "宋体",
    "Songti SC",
    "Noto Serif CJK SC",
    "Source Han Serif SC",
    "Microsoft YaHei",
    "微软雅黑",
    "PingFang SC",
    "Noto Sans CJK SC",
    "Source Han Sans SC",
    "WenQuanYi Zen Hei",
    "WenQuanYi Micro Hei",
    "AR PL UMing CN",
    "Droid Sans Fallback",
];

const FALLBACK_GENERIC_TC: &[&str] = &[
    "MingLiU",
    "PMingLiU",
    "Microsoft JhengHei",
    "PingFang TC",
    "Noto Sans CJK TC",
    "Noto Serif CJK TC",
    "SimSun",
];

const FALLBACK_GENERIC_JP: &[&str] = &[
    "Yu Gothic",
    "Meiryo",
    "MS Gothic",
    "Hiragino Kaku Gothic ProN",
    "Noto Sans CJK JP",
    "SimSun",
];

const FALLBACK_GENERIC_KR: &[&str] = &[
    "Malgun Gothic",
    "Apple SD Gothic Neo",
    "Noto Sans CJK KR",
    "SimSun",
];

/// Strip style suffixes like `,Bold` / `,Italic` / `-Regular` for alias matching.
fn clean_font_name(name: &str) -> &str {
    let base = name.split(',').next().unwrap_or(name).trim();
    if let Some((prefix, rest)) = base.split_once('+')
        && prefix.len() == 6
        && prefix.bytes().all(|b| b.is_ascii_uppercase())
    {
        return rest.trim();
    }
    base
}

/// Select the ordered OS family fallback chain for a requested font name and optional CID family.
pub fn fallback_families_for(
    requested_name: Option<&str>,
    cid_family: Option<&CidFamily>,
) -> Vec<&'static str> {
    let mut out: Vec<&'static str> = Vec::new();
    let push_all = |dst: &mut Vec<&'static str>, src: &[&'static str]| {
        for &item in src {
            if !dst.contains(&item) {
                dst.push(item);
            }
        }
    };

    if let Some(raw) = requested_name {
        let name = clean_font_name(raw);
        let lower = name.to_ascii_lowercase();

        if lower.contains("fangsong")
            || lower.contains("fzfs")
            || lower.contains("fzfangsong")
            || name.contains("仿宋")
        {
            push_all(&mut out, FALLBACK_FANGSONG);
        } else if lower.contains("kaiti")
            || lower.contains("fzkai")
            || lower.contains("stkaiti")
            || name.contains("楷体")
            || name.contains("楷")
        {
            push_all(&mut out, FALLBACK_KAITI);
        } else if lower.contains("yahei") || name.contains("雅黑") {
            push_all(&mut out, FALLBACK_YAHEI);
        } else if lower.contains("simhei")
            || lower.contains("heiti")
            || lower.contains("fzhei")
            || lower.contains("stheiti")
            || lower.contains("xihei")
            || name.contains("黑体")
            || name.contains("细黑")
        {
            push_all(&mut out, FALLBACK_HEITI);
        } else if lower.contains("xiaobiaosong")
            || lower.contains("dabiaosong")
            || name.contains("标宋")
        {
            push_all(&mut out, FALLBACK_BIAOSONG);
        } else if lower.contains("shusong")
            || lower.contains("zhongsong")
            || lower.contains("simsun")
            || lower.contains("nsimsun")
            || lower.contains("stsong")
            || lower.contains("songti")
            || lower.contains("song")
            || name.contains("宋体")
            || name.contains("书宋")
            || name.contains("中宋")
        {
            push_all(&mut out, FALLBACK_SONGTI);
        } else if lower.contains("hei") || lower.contains("gothic") || lower.contains("sans") {
            push_all(&mut out, FALLBACK_HEITI);
        }
    }

    match cid_family {
        Some(CidFamily::AdobeGB1) => push_all(&mut out, FALLBACK_GENERIC_GB),
        Some(CidFamily::AdobeCNS1) => push_all(&mut out, FALLBACK_GENERIC_TC),
        Some(CidFamily::AdobeJapan1) => push_all(&mut out, FALLBACK_GENERIC_JP),
        Some(CidFamily::AdobeKorea1) => push_all(&mut out, FALLBACK_GENERIC_KR),
        _ => {
            if out.is_empty() {
                push_all(&mut out, FALLBACK_GENERIC_GB);
            }
        }
    }

    out
}

fn is_cjk_collection(query: &FallbackFontQuery) -> bool {
    query.character_collection.as_ref().is_some_and(|cc| {
        matches!(
            cc.family,
            CidFamily::AdobeGB1
                | CidFamily::AdobeCNS1
                | CidFamily::AdobeJapan1
                | CidFamily::AdobeKorea1
        )
    })
}

fn looks_like_cjk_font_name(name: &str) -> bool {
    if !name.is_ascii() {
        return true;
    }
    let lower = name.to_ascii_lowercase();
    const EXPLICIT_SUBSTRS: &[&str] = &[
        "simsun",
        "nsimsun",
        "simhei",
        "fangsong",
        "kaiti",
        "yahei",
        "stsong",
        "stfangsong",
        "stkaiti",
        "stheiti",
        "songti",
        "heiti",
        "pingfang",
        "mingliu",
        "pmingliu",
        "hiragino",
        "meiryo",
        "malgun",
        "wenquanyi",
        "sourcehan",
        "notosanscjk",
        "notoserifcjk",
        "droidsansfallback",
        "fzxiao",
        "fzdabiao",
        "fzshu",
        "fzzhong",
        "fzfang",
        "fzkai",
        "fzhei",
        "cjk",
    ];
    if EXPLICIT_SUBSTRS.iter().any(|p| lower.contains(p)) {
        return true;
    }
    // Check prefix/word tokens so Latin names like "Apple Chancery" never match "han".
    lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|tok| matches!(tok, "han" | "song" | "ming" | "kai" | "hei" | "fang" | "fz"))
}

/// Shared `hayro` `InterpreterSettings` initialized once per process.
pub fn shared_interpreter_settings() -> &'static InterpreterSettings {
    static SETTINGS: OnceLock<InterpreterSettings> = OnceLock::new();
    SETTINGS.get_or_init(build_interpreter_settings)
}

/// Build `hayro` `InterpreterSettings` using embedded standard fonts/CMaps plus
/// cross-platform OS CJK font resolution via `fontique`.
pub fn build_interpreter_settings() -> InterpreterSettings {
    InterpreterSettings {
        font_resolver: Arc::new(|query: &FontQuery| match query {
            FontQuery::Standard(std_font) => Some(std_font.get_font_data()),
            FontQuery::Fallback(fb) => resolve_fallback_font(fb),
        }),
        warning_sink: Arc::new(|warn| {
            log_debug!("hayro", "interpreter warning: {:?}", warn);
        }),
        ..InterpreterSettings::default()
    }
}

fn resolve_fallback_font(fb: &FallbackFontQuery) -> Option<(FontData, u32)> {
    let primary_name = fb
        .post_script_name
        .as_deref()
        .or(fb.font_name.as_deref())
        .or(fb.font_family.as_deref());
    let cid_family = fb.character_collection.as_ref().map(|cc| &cc.family);
    let want_cjk = is_cjk_collection(fb) || primary_name.is_some_and(looks_like_cjk_font_name);

    if want_cjk {
        let cache_key: FontCacheKey = (
            [
                fb.post_script_name.clone(),
                fb.font_name.clone(),
                fb.font_family.clone(),
            ],
            cid_family_tag(cid_family),
            fb.is_bold,
            fb.is_italic,
        );
        let store = global_font_store();
        if let Some(cached) = store.get_cached(&cache_key) {
            if let Some(hit) = cached {
                return Some(hit);
            }
            return Some(fb.pick_standard_font().get_font_data());
        }

        let mut candidates: Vec<String> = Vec::new();
        for name in [
            fb.post_script_name.as_deref(),
            fb.font_name.as_deref(),
            fb.font_family.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            let cleaned = clean_font_name(name);
            if !cleaned.is_empty() && !candidates.iter().any(|c| c == cleaned) {
                candidates.push(cleaned.to_string());
            }
        }
        let mut static_refs: Vec<&str> = candidates.iter().map(String::as_str).collect();
        let aliases = fallback_families_for(primary_name, cid_family);
        for a in aliases {
            if !static_refs.contains(&a) {
                static_refs.push(a);
            }
        }

        let found = store
            .resolve_from_families(&static_refs, fb.is_bold, fb.is_italic)
            .or_else(|| store.resolve_from_families(FALLBACK_GENERIC_GB, fb.is_bold, fb.is_italic));
        store.insert_cached(cache_key, found.clone());
        if let Some(hit) = found {
            return Some(hit);
        }
    }

    // Standard Latin fallback (always works via hayro's embedded-fonts feature).
    Some(fb.pick_standard_font().get_font_data())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alias_mapping_covers_official_ceb_fonts() {
        let fs = fallback_families_for(Some("FangSong_GB2312"), Some(&CidFamily::AdobeGB1));
        assert_eq!(fs[0], "FangSong");
        assert!(fs.contains(&"STFangsong"));

        let xb = fallback_families_for(Some("FZXiaoBiaoSong-B05S"), Some(&CidFamily::AdobeGB1));
        assert_eq!(xb[0], "FZXiaoBiaoSong-B05S");
        assert!(xb.contains(&"SimSun"));

        let kt = fallback_families_for(Some("ABCDEF+楷体_GB2312,Bold"), None);
        assert_eq!(kt[0], "KaiTi");

        let ht = fallback_families_for(Some("SimHei"), Some(&CidFamily::AdobeGB1));
        assert_eq!(ht[0], "SimHei");
    }

    #[test]
    fn looks_like_cjk_rejects_latin_false_positives() {
        assert!(!looks_like_cjk_font_name("Apple Chancery"));
        assert!(!looks_like_cjk_font_name("Times New Roman"));
        assert!(!looks_like_cjk_font_name("Tahoma"));
        assert!(looks_like_cjk_font_name("FangSong_GB2312"));
        assert!(looks_like_cjk_font_name("FZXiaoBiaoSong-B05S"));
        assert!(looks_like_cjk_font_name("宋体"));
    }

    #[test]
    fn fallback_respects_secondary_family_with_identical_postscript_names() {
        let store = global_font_store();
        for family in ["SimSun", "KaiTi", "Arial", "Times New Roman"] {
            let fb = FallbackFontQuery {
                post_script_name: Some("Missing-CJK-Review".into()),
                font_family: Some(family.to_string()),
                character_collection: Some(
                    hayro::hayro_interpret::hayro_cmap::CharacterCollection {
                        family: CidFamily::AdobeGB1,
                        supplement: 5,
                    },
                ),
                ..FallbackFontQuery::default()
            };
            let actual = resolve_fallback_font(&fb).unwrap();
            let expected = store
                .resolve_from_families(&[family], false, false)
                .or_else(|| store.resolve_from_families(FALLBACK_GENERIC_GB, false, false))
                .unwrap_or_else(|| fb.pick_standard_font().get_font_data());
            assert_eq!(actual.1, expected.1, "{family}");
            assert!((*actual.0).as_ref() == (*expected.0).as_ref(), "{family}");
        }
    }

    #[test]
    fn system_cjk_fallback_loads_real_font_bytes() {
        let fb = FallbackFontQuery {
            post_script_name: Some("FangSong".to_string()),
            character_collection: Some(hayro::hayro_interpret::hayro_cmap::CharacterCollection {
                family: CidFamily::AdobeGB1,
                supplement: 5,
            }),
            ..FallbackFontQuery::default()
        };
        let resolved = resolve_fallback_font(&fb).expect("should resolve a font");
        assert!(!(*resolved.0).as_ref().is_empty());
        // Only assert >100 KiB when the host OS actually ships a CJK font.
        let has_sys_cjk = global_font_store()
            .resolve_from_families(FALLBACK_GENERIC_GB, false, false)
            .is_some();
        if has_sys_cjk {
            assert!(
                (*resolved.0).as_ref().len() > 100_000,
                "expected real CJK font bytes, got {} bytes",
                (*resolved.0).as_ref().len()
            );
        }
    }
}
