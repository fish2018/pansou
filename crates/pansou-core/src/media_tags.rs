use regex::{Regex, RegexSet};
use serde::{Serialize, Serializer, ser::SerializeSeq};
use std::{
    sync::LazyLock,
    time::{Duration, Instant},
};

pub const MEDIA_TAGS_VERSION: u8 = 1;
pub const MEDIA_TAGS_REVISION: u32 = 1;
const PROCESSED: u64 = 1 << 63;

// Cache format uses these stable bit positions. Append new names at the end.
const NAMES: [&str; 54] = [
    "8K",
    "4K",
    "1080p",
    "1080i",
    "720p",
    "BluRay",
    "WEB-DL",
    "WEBRip",
    "原盘",
    "REMUX",
    "SDR",
    "HDR",
    "HDR10",
    "HDR10+",
    "HLG",
    "HDR Vivid",
    "DV",
    "DV P5",
    "DV P7",
    "DV P8",
    "DV P8.1",
    "臻彩",
    "臻彩MAX",
    "臻彩MAX+",
    "AVC",
    "HEVC",
    "AV1",
    "59.94fps",
    "60fps",
    "120fps",
    "Atmos",
    "TrueHD",
    "DTS-HD MA",
    "DTS:X",
    "AAC",
    "AC-3",
    "E-AC-3",
    "国语",
    "粤语",
    "双音轨",
    "中字",
    "简中",
    "繁中",
    "内封",
    "外挂",
    "硬字幕",
    "特效字幕",
    "导演剪辑版",
    "未删减",
    "合集",
    "多版本",
    "全集",
    "完结",
    "更新",
];
const VALUES: u64 = (1 << NAMES.len()) - 1;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct MediaTags(u64);

impl MediaTags {
    pub fn is_processed(self) -> bool {
        self.0 & PROCESSED != 0
    }

    pub fn is_empty(&self) -> bool {
        self.0 & VALUES == 0
    }

    pub fn bits(self) -> u64 {
        self.0
    }

    pub fn from_bits(bits: u64) -> Option<Self> {
        (bits == 0 || (bits & PROCESSED != 0 && bits & !(PROCESSED | VALUES) == 0))
            .then_some(Self(bits))
    }

    pub fn names(self) -> impl Iterator<Item = &'static str> {
        let mut bits = self.0 & VALUES;
        std::iter::from_fn(move || {
            if bits == 0 {
                return None;
            }
            let index = bits.trailing_zeros() as usize;
            bits &= bits - 1;
            Some(NAMES[index])
        })
    }
}

impl Serialize for MediaTags {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(Some((self.0 & VALUES).count_ones() as usize))?;
        for name in self.names() {
            seq.serialize_element(name)?;
        }
        seq.end()
    }
}

const fn bit(index: u32) -> u64 {
    1 << index
}
const fn range(first: u32, end: u32) -> u64 {
    (bit(end) - 1) ^ (bit(first) - 1)
}
const RES: u64 = range(0, 5);
const SOURCE: u64 = range(5, 8);
const FORM: u64 = range(8, 10);
const HDR: u64 = range(10, 16);
const DV: u64 = range(16, 21);
const VIVID: u64 = range(21, 24);
const VIDEO: u64 = range(24, 27);
const FPS: u64 = range(27, 30);
const SUBTITLE: u64 = range(40, 43);
const MULTI: u64 = bit(50);
const VIDEO_SPECS: u64 = RES | SOURCE | FORM | HDR | DV | VIVID | VIDEO | FPS;
const EXCLUSIVE: [u64; 7] = [RES, SOURCE, FORM, DV, VIVID, VIDEO, FPS];

// ASCII boundaries allow adjacent Chinese text, while rejecting embedded ASCII IDs.
const RULES: [&str; 54] = [
    r"(?-u:\b)(?:8k|4320p|7680 ?[x×] ?4320)(?-u:\b)",
    r"(?-u:\b)(?:4k(?:60|120)(?: ?fps)?|4k(?:hdr(?:[. -]?10(?:\+| ?plus)?)?)?|2160p(?:60|120)?|(?:3840|4096) ?[x×] ?2160)(?-u:\b)",
    r"(?-u:\b)1080p(?-u:\b)",
    r"(?-u:\b)1080i(?-u:\b)",
    r"(?-u:\b)720p(?-u:\b)",
    r"(?-u:\b)blu[. -]?ray(?-u:\b)|[蓝藍]光",
    r"(?-u:\b)web[. -]?dl(?-u:\b)",
    r"(?-u:\b)web[. -]?rip(?-u:\b)",
    r"原[盘盤碟]|完整[蓝藍]光|(?-u:\b)(?:bdmv|br[. -]?disk|(?:full|complete)[. -]+blu[. -]?ray)(?-u:\b)",
    r"(?-u:\b)re[. -]?mux(?-u:\b)|重封[装裝]|[无無][损損]封[装裝]",
    r"(?-u:\b)sdr(?-u:\b)",
    r"(?-u:\b)(?:4k)?hdr(?-u:\b)",
    r"(?-u:\b)(?:4k)?hdr[. -]?10(?-u:\b)",
    r"(?-u:\b)(?:4k)?hdr[. -]?10(?:\+| ?plus(?-u:\b))",
    r"(?-u:\b)(?:hlg|hybrid[. -]log[. -]gamma)(?-u:\b)",
    r"(?-u:\b)hdr[. -]?vivid(?-u:\b)|菁彩影像",
    r"(?-u:\b)(?:dv|dovi|dolby[. -]?vision)(?-u:\b)|杜比[视視]界",
    r"(?:(?-u:\b)(?:dv|dovi)(?:[. -]*(?:profile[. -]*|p[. -]*)?)|杜比[视視]界[. -]*p?)0?5(?-u:\b)|(?-u:\b)(?:dvhe|dvh1)\.05\.[0-9]{2}(?-u:\b)",
    r"(?:(?-u:\b)(?:dv|dovi)(?:[. -]*(?:profile[. -]*|p[. -]*)?)|杜比[视視]界[. -]*p?)0?7(?-u:\b)|(?-u:\b)(?:dvhe|dvh1)\.07\.[0-9]{2}(?-u:\b)",
    r"(?:(?-u:\b)(?:dv|dovi)(?:[. -]*(?:profile[. -]*|p[. -]*)?)|杜比[视視]界[. -]*p?)0?8(?-u:\b)|(?-u:\b)(?:dvhe|dvh1)\.08\.[0-9]{2}(?-u:\b)",
    r"(?:(?-u:\b)(?:dv|dovi)(?:[. -]*(?:profile[. -]*|p[. -]*)?)|杜比[视視]界[. -]*p?)0?8\.1(?-u:\b)",
    r"臻彩",
    r"臻彩 ?max(?-u:\b)",
    r"臻彩 ?max\+",
    r"(?-u:\b)(?:h\.?264|x264|avc)(?-u:\b)",
    r"(?-u:\b)(?:h\.?265|x265|hevc)(?-u:\b)",
    r"(?-u:\b)av0?1(?-u:\b)",
    r"(?-u:\b)59\.94 ?(?:fps(?-u:\b)|[帧幀])",
    r"(?-u:\b)(?:60 ?(?:fps(?-u:\b)|[帧幀])|(?:4k|2160p)60(?:fps)?(?-u:\b))",
    r"(?-u:\b)(?:120 ?(?:fps(?-u:\b)|[帧幀])|(?:4k|2160p)120(?:fps)?(?-u:\b))",
    r"(?-u:\b)atmos(?-u:\b)|杜比全景[声聲]",
    r"(?-u:\b)true[. -]?hd(?-u:\b)",
    r"(?-u:\b)dts[. -]?hd[. -]?(?:ma|master audio)(?-u:\b)",
    r"(?-u:\b)dts[:-]x(?-u:\b)",
    r"(?-u:\b)aac(?-u:\b)",
    r"(?-u:\b)ac[. -]?3(?-u:\b)",
    r"(?-u:\b)(?:e[. -]?ac[. -]?3|ddp(?:[257]\.1)?)(?-u:\b)|(?-u:\b)dd\+",
    r"[国國][语語配]|普通[话話]|[国國][粤粵](?:[双雙多](?:[语語]|音[轨軌]))|(?-u:\b)mandarin(?-u:\b)",
    r"[粤粵][语語配]|[国國][粤粵](?:[双雙多](?:[语語]|音[轨軌]))|(?-u:\b)cantonese(?-u:\b)",
    r"[双雙]音[轨軌]|[国國][粤粵][双雙][语語]|[双雙][语語]音[轨軌]|(?-u:\b)dual[. -]audio(?-u:\b)",
    r"中字|中文字幕",
    r"[简簡]中|[简簡][体體](?:中文|字幕)|(?:内封|內封|字幕|内嵌|内置)[ :：]*[简簡]繁|[简簡]繁英?(?:字幕|特效)",
    r"繁中|繁[体體](?:中文|字幕)|(?:内封|內封|字幕|内嵌|内置)[ :：]*[简簡]繁|[简簡]繁英?(?:字幕|特效)",
    r"[内內]封|封[装裝][软軟]字幕",
    r"外[挂掛]",
    r"硬字幕|[烧燒][录錄]字幕|(?-u:\b)hardsub(?-u:\b)",
    r"特效(?:字幕|中字)",
    r"[导導]演剪[辑輯]|(?-u:\b)director['’]s[. -]cut(?-u:\b)",
    r"未[删刪][减減]|[无無][删刪][减減]|(?-u:\b)uncut(?-u:\b)",
    r"合集",
    r"[双雙多]版本|[两兩]版",
    r"全集|全[0-9]+集|[0-9]+集全",
    r"完[结結]",
    r"(?:更新(?:至|到|第)?|更(?:至|到)?)[ :：]*[0-9]+集|更新[ :：]*ep[. -]?[0-9]+",
];
static MATCH: LazyLock<RegexSet> =
    LazyLock::new(|| RegexSet::new(RULES).unwrap_or_else(|err| panic!("media aliases: {err}")));
static URL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)(?:[a-z][a-z0-9+.-]*://|magnet:\?)[^\s\p{Han}<>\"']+|</?(?:em|mark|b|strong)(?:\s+[^>]*|\s*)>"#).unwrap_or_else(|err| panic!("media URL and markup: {err}"))
});
static CONVERT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:8k|4k|4320p|2160p|1080[pi]|720p)[ ]*(?:[转轉](?:[为為成]|码为|碼為)?|->|→)[ ]*(8k|4k|4320p|2160p|1080[pi]|720p)(?-u:\b)").unwrap_or_else(|err| panic!("media conversion: {err}"))
});
static LIMITED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:仅|僅|只限|限于|限於|只有|独家|獨家).{0,14}(?:夸克|迅雷|百度|阿里|[云雲]盘|[云雲]盤|[网網][盘盤]|第.{0,5}季|[sS][0-9]{1,2})|(?:夸克|迅雷|百度|阿里|uc)\s*(?:盘|盤)?\s*(?:[sS][0-9]{1,2}|第.{0,5}季)").unwrap_or_else(|err| panic!("media scope: {err}"))
});
static ALTERNATIVES: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\s*(?:[|｜／；;、]|\s/\s|\s\+\s|分别|分別|二选一|二選一)\s*")
        .unwrap_or_else(|err| panic!("version boundaries: {err}"))
});
static NON_VIDEO: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"有[声聲][书書]|(?:音[乐樂]专[辑輯]|無損音樂|无损音乐|(?:[a-z]+ ?)?安装镜像|[软軟]件安装|[教课課]程|(?-u:\b)windows\b.{0,40}(?:iso|镜像)|(?-u:\b)(?:hp|pavilion)[ .-]+(?:pavilion[ .-]+)?dv[578]|dv[摄攝]像机)").unwrap_or_else(|err| panic!("non-video evidence: {err}"))
});
static NEGATED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
    r"(?i)(?:不支持|不含|没有|沒有|无|無|非|\bno\s+)(?:[ :：]*)(hdr(?:10\+?)?|dolby[. -]?vision|杜比[视視]界|atmos|杜比全景[声聲]|dv(?:[. -]*p?[578](?:\.1)?)?|8k|4k|2160p|1080p|720p)|((?-u:\b)(?:4k|8k|2160p|1080p|720p)(?-u:\b))(?:待补|待補|待更新)"
).unwrap_or_else(|err| panic!("negated media specification: {err}"))
});
static DV_AUDIO: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?-u:\b)dv\s+[578](?:\.[01])?\s*(?:声道|聲道|ch\b)")
        .unwrap_or_else(|err| panic!("audio channel notation: {err}"))
});
static DV_SUFFIX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?-u:\b)(?:dv|dovi)[. -]*(?:profile[. -]*|p[. -]*)?(?:5\.[0-9]+|7\.[0-9]+|8\.(?:[02-9][0-9]*|1[0-9]+))(?-u:\b)").unwrap_or_else(|err| panic!("unsupported profile spelling: {err}"))
});

pub fn restricted_media_scope(text: &str) -> bool {
    LIMITED.is_match(text)
}

// Each conflicting family stays blocked as more declarations for the same URL arrive.
#[derive(Clone, Copy, Default)]
pub struct MediaEvidence {
    bits: u64,
    blocked: u64,
}

impl MediaEvidence {
    pub fn tags(self) -> MediaTags {
        MediaTags(PROCESSED | self.bits)
    }

    pub fn combine(self, other: Self) -> Self {
        Self {
            bits: self.bits | other.bits,
            blocked: self.blocked | other.blocked,
        }
        .resolve()
    }

    pub fn with_fallback(self, fallback: Self) -> Self {
        let merged = self.combine(fallback);
        if merged.blocked & VIDEO_SPECS & !(self.blocked | fallback.blocked) != 0 {
            return self;
        }
        merged
    }

    fn resolve(mut self) -> Self {
        self.bits &= !self.blocked;
        if self.bits & (HDR & !(bit(10) | bit(11))) != 0 {
            self.bits &= !bit(11);
        }
        if self.bits & bit(13) != 0 {
            self.bits &= !bit(12);
        }
        if self.bits & (DV & !bit(16)) != 0 {
            self.bits &= !bit(16);
        }
        if self.bits & bit(20) != 0 {
            self.bits &= !bit(19);
        }
        if self.bits & (VIVID & !bit(21)) != 0 {
            self.bits &= !bit(21);
        }
        if self.bits & bit(23) != 0 {
            self.bits &= !bit(22);
        }
        if self.bits & (SUBTITLE & !bit(40)) != 0 {
            self.bits &= !bit(40);
        }
        for family in EXCLUSIVE {
            if (self.bits & family).count_ones() > 1 {
                let known_parent = match family {
                    DV => bit(16),
                    VIVID => bit(21),
                    _ => 0,
                };
                self.blocked |= family & !known_parent;
                self.bits = (self.bits & !family) | known_parent;
            }
        }
        if self.bits & bit(10) != 0 && self.bits & ((HDR & !bit(10)) | DV) != 0 {
            self.blocked |= HDR | DV;
            self.bits &= !(HDR | DV);
        }
        self
    }
}

fn normalize(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '！'..='～' => char::from_u32(c as u32 - 0xfee0)
                .unwrap_or(c)
                .to_ascii_lowercase(),
            '　' => ' ',
            '_' => '.',
            _ => c.to_ascii_lowercase(),
        })
        .collect()
}

fn declarations(text: &str) -> MediaEvidence {
    let mut negated = 0;
    let positive = NEGATED.replace_all(text, |matched: &regex::Captures<'_>| {
        if let Some(raw) = matched.get(1) {
            let bits = MATCH
                .matches(raw.as_str())
                .iter()
                .fold(0, |bits, n| bits | bit(n as u32));
            negated |= if raw.as_str().starts_with("dv") || bits & DV != 0 {
                DV
            } else {
                bits
            };
        }
        " "
    });
    let bare_dv = DV_AUDIO.replace_all(&positive, " ");
    let text = DV_SUFFIX.replace_all(&bare_dv, " ");
    let mut bits = MATCH
        .matches(&text)
        .iter()
        .fold(0, |bits, n| bits | bit(n as u32));
    if let Some(target) = CONVERT.captures(&text).and_then(|m| m.get(1)) {
        bits = (bits & !RES)
            | MATCH
                .matches(target.as_str())
                .iter()
                .fold(0, |b, n| b | bit(n as u32));
    }
    let named_vision = text.contains("dovi")
        || text.contains("dolby vision")
        || text.contains("dolbyvision")
        || text.contains("杜比视界")
        || text.contains("杜比視界");
    if !named_vision && bits & ((VIDEO_SPECS & !DV) | bit(30)) == 0 && bits & (DV & !bit(16)) == 0 {
        bits &= !bit(16);
    }
    if text.contains("臻彩严选") || text.contains("臻彩嚴選") {
        bits &= !VIVID;
    }
    if (text.contains("双语字幕") || text.contains("雙語字幕"))
        && !text.contains("音轨")
        && !text.contains("音軌")
    {
        bits &= !bit(39);
    }
    let mut blocked = negated;
    if ["非原盘", "非原盤", "不是原盘", "不是原盤"]
        .iter()
        .any(|s| text.contains(s))
    {
        blocked |= FORM;
    }
    if [
        "原盘压制",
        "原盤壓製",
        "原盘转码",
        "原盤轉碼",
        "原盘提取",
        "原盤提取",
        "原盘renux",
        "原盤renux",
        "bdrip",
        "brrip",
    ]
    .iter()
    .any(|s| text.contains(s))
    {
        blocked |= bit(8);
    }
    if bits & bit(9) != 0 {
        bits &= !bit(8);
    }
    if bits & bit(5) == 0
        && !text.contains("remux")
        && !text.contains("re-mux")
        && !text.contains("re mux")
        && !text.contains("re.mux")
    {
        bits &= !bit(9);
    }
    if ["未完结", "未完結", "尚未完结", "尚未完結"]
        .iter()
        .any(|s| text.contains(s))
    {
        blocked |= bit(52);
    }
    if [
        "无中字",
        "無中字",
        "无字幕",
        "無字幕",
        "无中文字幕",
        "無中文字幕",
    ]
    .iter()
    .any(|s| text.contains(s))
    {
        blocked |= SUBTITLE;
    }
    MediaEvidence { bits, blocked }.resolve()
}

fn families(mut bits: u64) -> u64 {
    if bits & DV != 0 {
        bits |= bit(16);
    }
    if bits & bit(20) != 0 {
        bits |= bit(19);
    }
    if bits & VIVID != 0 {
        bits |= bit(21);
    }
    if bits & SUBTITLE != 0 {
        bits |= bit(40);
    }
    bits
}

#[derive(Default)]
pub struct MediaTagBudget {
    bytes: usize,
    elapsed: Duration,
}

impl MediaTagBudget {
    pub fn available(&self) -> bool {
        self.elapsed < Duration::from_millis(5) && self.bytes < 2 << 20
    }

    pub fn warm_up() {
        LazyLock::force(&MATCH);
        LazyLock::force(&URL);
        LazyLock::force(&CONVERT);
        LazyLock::force(&LIMITED);
        LazyLock::force(&ALTERNATIVES);
        LazyLock::force(&NON_VIDEO);
        LazyLock::force(&NEGATED);
        LazyLock::force(&DV_AUDIO);
        LazyLock::force(&DV_SUFFIX);
        // Prime the search caches before charging the first source's budget.
        let _ = Self::default().read("仙逆 1080p 4K DV7 WEB-DL 简中", 512);
    }

    // Return None if evidence was truncated or the source's CPU budget is exhausted.
    pub fn read(&mut self, text: &str, max_chars: usize) -> Option<MediaEvidence> {
        if !self.available()
            || self.bytes.saturating_add(text.len()) > 2 << 20
            || (text.len() > max_chars && text.chars().nth(max_chars).is_some())
        {
            return None;
        }
        self.bytes += text.len();
        let start = Instant::now();
        let normalized = normalize(text);
        let clean = URL.replace_all(&normalized, " ");
        let evidence = if NON_VIDEO.is_match(&clean) || LIMITED.is_match(&clean) {
            MediaEvidence::default()
        } else {
            let parsed = declarations(&clean);
            let mut groups = ALTERNATIVES.split(&clean).filter_map(|part| {
                let group = declarations(part);
                (group.bits & VIDEO_SPECS != 0 || group.bits & FORM != 0).then_some(group.bits)
            });
            if (parsed.bits & MULTI != 0 || parsed.blocked & VIDEO_SPECS != 0)
                && let Some(first) = groups.next()
                && let Some(second) = groups.next()
            {
                let common = groups.fold(families(first) & families(second), |bits, next| {
                    bits & families(next)
                });
                MediaEvidence {
                    bits: common | MULTI,
                    blocked: 0,
                }
                .resolve()
            } else if parsed.bits & MULTI != 0 {
                MediaEvidence {
                    bits: MULTI | (parsed.bits & range(47, 54)),
                    blocked: VIDEO_SPECS,
                }
                .resolve()
            } else {
                parsed
            }
        };
        self.elapsed += start.elapsed();
        Some(evidence)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_release_names_and_rejects_ambiguous_words() {
        MediaTagBudget::warm_up();
        for (title, expected) in [
            (
                "4K HDR10+杜比全景声 内封简繁",
                &["4K", "HDR10+", "Atmos", "简中", "繁中", "内封"][..],
            ),
            (
                "4K 臻彩MAX＋ 60FPS 杜比环绕声 内嵌简中",
                &["4K", "臻彩MAX+", "60fps", "简中"],
            ),
            ("８Ｋ １２０幀 HEVC", &["8K", "HEVC", "120fps"]),
            ("4K.dv7", &["4K", "DV P7"]),
            ("DoVi.Profile.7", &["DV P7"]),
            ("dvhe.08.01 DV8.1", &["DV P8.1"]),
            ("4K转1080P", &["1080p"]),
            ("4KHDR10+ DTSHDMA", &["4K", "HDR10+", "DTS-HD MA"]),
            ("4K待补，现有1080p", &["1080p"]),
            ("4K 不含杜比视界 不支持HDR10", &["4K"]),
            ("蓝光原盘REMUX", &["BluRay", "REMUX"]),
            ("国语中字", &["国语", "中字"]),
            ("DV5、DV7 两版", &["DV", "多版本"]),
            ("4K 国语版 / 1080p 粤语版", &["多版本"]),
            (
                "4K SDR 60帧 + 4K DV 60帧 + 4K HDR10 60帧",
                &["4K", "60fps", "多版本"],
            ),
            ("菁彩影像 HDR Vivid", &["HDR Vivid"]),
            ("48kHz FHD 菁彩声 杜比 108p", &[]),
            ("DV 7.1声道", &[]),
            ("DV8.10", &[]),
            ("HP Pavilion dv7", &[]),
            ("Windows ISO", &[]),
            ("非原盘 REMUX 未完结 无中字 双语字幕", &[]),
            ("https://example.com/4K?x=DV7 臻彩严选", &[]),
            ("迅雷S05为8K版", &[]),
        ] {
            let actual: Vec<_> = MediaTagBudget::default()
                .read(title, 512)
                .unwrap()
                .tags()
                .names()
                .collect();
            assert_eq!(actual, expected, "{title}");
        }
    }

    #[test]
    fn duplicate_resolution_conflict_stays_unknown() {
        MediaTagBudget::warm_up();
        let mut budget = MediaTagBudget::default();
        let a = budget.read("60.1080p.HD国语中字", 512).unwrap();
        let b = budget.read("60.2160p.HD国语中字", 512).unwrap();
        for (a, b) in [(a, b), (b, a)] {
            assert_eq!(
                a.combine(b).combine(a).tags().names().collect::<Vec<_>>(),
                ["国语", "中字"]
            );
        }
    }
}
