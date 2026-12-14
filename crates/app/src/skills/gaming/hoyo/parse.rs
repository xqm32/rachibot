//! Announcement payload decoding, category classification, and noise filtering for `HoYoverse` games.

use std::collections::HashSet;

use rb_core::html::extract_text;
use rb_core::media::collapse_whitespace;
use rb_core::time::{SHANGHAI_OFFSET_SECS, parse_datetime_with_default_offset};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum HoyoGame {
    Ys,
    Sr,
    Zzz,
    Hyg,
    Bh3,
}

impl HoyoGame {
    pub(super) const ALL: [Self; 5] = [Self::Ys, Self::Sr, Self::Zzz, Self::Hyg, Self::Bh3];

    pub(super) const fn code(self) -> &'static str {
        match self {
            Self::Ys => "ys",
            Self::Sr => "sr",
            Self::Zzz => "zzz",
            Self::Hyg => "hyg",
            Self::Bh3 => "bh3",
        }
    }

    pub(super) const fn emoji(self) -> &'static str {
        match self {
            Self::Ys => "✨",
            Self::Sr => "🚂",
            Self::Zzz => "📺",
            Self::Hyg => "🪐",
            Self::Bh3 => "☄️",
        }
    }

    pub(super) const fn url(self) -> &'static str {
        match self {
            Self::Ys => {
                "https://hk4e-ann-api.mihoyo.com/common/hk4e_cn/announcement/api/getAnnList?game=hk4e&game_biz=hk4e_cn&lang=zh-cn&bundle_id=hk4e_cn&platform=pc&region=cn_gf01&level=55&uid=100000000"
            }
            Self::Sr => {
                "https://hkrpg-ann-api.mihoyo.com/common/hkrpg_cn/announcement/api/getAnnList?game=hkrpg&game_biz=hkrpg_cn&lang=zh-cn&bundle_id=hkrpg_cn&platform=pc&region=prod_gf_cn&level=60&uid=100000000"
            }
            Self::Zzz => {
                "https://announcement-static.mihoyo.com/common/nap_cn/announcement/api/getAnnList?game=nap&game_biz=nap_cn&lang=zh-cn&bundle_id=nap_cn&channel_id=1&platform=pc&region=prod_gf_cn&level=50&uid=10000000"
            }
            Self::Hyg => {
                "https://hyg-ann-api.mihoyo.com/common/hyg_cn/announcement/api/getAnnList?game=hyg&game_biz=hyg_cn&lang=zh-cn&bundle_id=hyg_cn&channel_id=1&platform=pc&region=prod_gf_cn&level=60&uid=100000000"
            }
            Self::Bh3 => {
                "https://ann-api.mihoyo.com/common/bh3_cn/announcement/api/getAnnList?game=bh3&game_biz=bh3_cn&lang=zh-cn&bundle_id=bh3_cn&platform=pc&region=android01&level=80&uid=100000000"
            }
        }
    }

    pub(super) fn parse_alias(lower: &str) -> Option<Self> {
        match lower {
            "ys" | "genshin" | "gi" | "原神" => Some(Self::Ys),
            "sr" | "hsr" | "starrail" | "星铁" | "崩铁" | "星穹铁道" => Some(Self::Sr),
            "zzz" | "jql" | "绝区零" => Some(Self::Zzz),
            "hyg" | "xbgd" | "pp" | "petitplanet" | "星布谷地" | "星布" | "谷地" => {
                Some(Self::Hyg)
            }
            "bh3" | "hi3" | "崩3" | "崩坏3" => Some(Self::Bh3),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum HoyoCategory {
    #[default]
    All,
    Bp,
    Banner,
    Version,
    Event,
}

impl HoyoCategory {
    pub(super) fn parse_alias(lower: &str) -> Option<Self> {
        match lower {
            "bp" | "月卡" | "大月卡" | "纪行" | "勋礼" | "城募" | "凭证" => {
                Some(Self::Bp)
            }
            "banner" | "pool" | "卡池" | "池" | "抽卡" | "祈愿" | "跃迁" | "补给" => {
                Some(Self::Banner)
            }
            "ver" | "version" | "版本" => Some(Self::Version),
            "event" | "活动" => Some(Self::Event),
            _ => None,
        }
    }

    const fn priority(self) -> u8 {
        match self {
            Self::Bp => 0,
            Self::Version => 1,
            Self::Banner => 2,
            Self::Event | Self::All => 3,
        }
    }

    pub(super) const fn icon(self) -> &'static str {
        match self {
            Self::Bp => "🎫",
            Self::Version => "📦",
            Self::Banner => "🎲",
            Self::Event | Self::All => "🎉",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct HoyoEvent {
    game: HoyoGame,
    ann_id: i64,
    pub(super) title: String,
    pub(super) category: HoyoCategory,
    pub(super) start_unix: i64,
    pub(super) end_unix: i64,
}

impl HoyoEvent {
    pub(super) const fn next_milestone(&self, now: i64) -> i64 {
        if self.start_unix > now {
            self.start_unix
        } else {
            self.end_unix
        }
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub(crate) struct AnnResp {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    pub(super) retcode: i64,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    pub(super) message: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    data: AnnData,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct AnnData {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    list: Vec<AnnGroup>,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    pic_list: Vec<PicAnnGroup>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct PicAnnGroup {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    type_list: Vec<AnnGroup>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct AnnGroup {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    list: Vec<AnnItem>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct AnnItem {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    ann_id: i64,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    title: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    subtitle: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    start_time: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    end_time: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    tag_label: String,
}

const HOYO_BP_KW: &[&str] = &[
    "纪行",
    "无名勋礼",
    "丽都城募",
    "作战凭证",
    "络米足迹",
    "旅行季卡",
    "奇物相遇卡",
];
const HOYO_BANNER_KW: &[&str] = &[
    "祈愿",
    "跃迁",
    "频段",
    "补给",
    "调频",
    "奇域秘藏",
    "卓越搭档",
];
const HOYO_VER_KW: &[&str] = &["版本更新说明", "版本更新公告", "更新公告", "全新内容一览"];
const HOYO_NOISE_KW: &[&str] = &[
    "防沉迷",
    "公平运营",
    "隐私保护",
    "谨防诈骗",
    "封号名单",
    "问题修复",
    "已知问题",
    "游戏优化",
    "游戏调研",
    "有奖问卷",
    "客服",
    "社媒",
    "社区一览",
    "官方社媒",
    "FAQ",
    "周边",
    "企业微信",
    "战绩工具",
    "战绩更新",
    "羁绊命名",
    "处理方案",
    "声明",
    "资源更新通知",
    "内容展示页",
    "小程序",
    "每日签到",
    "商城",
    "外挂",
    "违规行为",
    "常见问题答疑",
    "社区友好公约",
    "内容创作指引",
    "设备推荐清单",
];

fn clean_hoyo_text(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.contains('<') {
        collapse_whitespace(&extract_text(trimmed))
    } else {
        collapse_whitespace(trimmed)
    }
}

fn classify_event(title: &str, subtitle: &str, tag_label: &str) -> HoyoCategory {
    if HOYO_BP_KW
        .iter()
        .any(|kw| title.contains(kw) || subtitle.contains(kw))
    {
        return HoyoCategory::Bp;
    }
    if tag_label == "扭蛋" || tag_label == "卡池公告" {
        return HoyoCategory::Banner;
    }
    if HOYO_BANNER_KW.iter().any(|kw| title.contains(kw)) {
        return HoyoCategory::Banner;
    }
    if HOYO_VER_KW.iter().any(|kw| title.contains(kw)) {
        return HoyoCategory::Version;
    }
    HoyoCategory::Event
}

pub(crate) fn extract_hoyo_events(
    game: HoyoGame,
    resp: AnnResp,
    now_unix: i64,
    include_all: bool,
) -> Vec<HoyoEvent> {
    let mut raw_items = Vec::new();
    for g in resp.data.list {
        raw_items.extend(g.list);
    }
    for p in resp.data.pic_list {
        for g in p.type_list {
            raw_items.extend(g.list);
        }
    }

    let mut seen_ids = HashSet::new();
    let mut seen_fallback = HashSet::new();
    let mut events = Vec::new();

    for item in raw_items {
        let title = clean_hoyo_text(&item.title);
        if title.is_empty() {
            continue;
        }
        let subtitle = clean_hoyo_text(&item.subtitle);
        let tag_label = item.tag_label.trim();
        let Some(end_unix) =
            parse_datetime_with_default_offset(item.end_time.trim(), SHANGHAI_OFFSET_SECS)
        else {
            continue;
        };
        if end_unix <= now_unix {
            continue;
        }
        let start_unix =
            parse_datetime_with_default_offset(item.start_time.trim(), SHANGHAI_OFFSET_SECS)
                .unwrap_or(now_unix);

        if item.ann_id > 0 {
            if !seen_ids.insert(item.ann_id) {
                continue;
            }
        } else if !seen_fallback.insert(format!("{title}|{}", item.end_time)) {
            continue;
        }

        let cat = classify_event(&title, &subtitle, tag_label);
        if !include_all {
            if end_unix - now_unix > 120 * 86_400 || end_unix - start_unix > 180 * 86_400 {
                continue;
            }
            if cat == HoyoCategory::Event && HOYO_NOISE_KW.iter().any(|kw| title.contains(kw)) {
                continue;
            }
        }

        events.push(HoyoEvent {
            game,
            ann_id: item.ann_id,
            title,
            category: cat,
            start_unix,
            end_unix,
        });
    }

    events.sort_by(|a, b| {
        a.next_milestone(now_unix)
            .cmp(&b.next_milestone(now_unix))
            .then_with(|| a.category.priority().cmp(&b.category.priority()))
            .then_with(|| a.title.cmp(&b.title))
    });
    events
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn extract_classifies_and_filters_noise() {
        let resp = AnnResp {
            retcode: 0,
            message: String::new(),
            data: AnnData {
                list: vec![AnnGroup {
                    list: vec![
                        AnnItem {
                            ann_id: 1,
                            title: "「纪行」第52期开启".to_string(),
                            subtitle: String::new(),
                            start_time: "2026-12-10 04:00:00".to_string(),
                            end_time: "2026-12-30 03:59:59".to_string(),
                            tag_label: String::new(),
                        },
                        AnnItem {
                            ann_id: 2,
                            title: "防沉迷系统升级公告".to_string(),
                            subtitle: String::new(),
                            start_time: "2026-12-01 00:00:00".to_string(),
                            end_time: "2026-12-30 00:00:00".to_string(),
                            tag_label: String::new(),
                        },
                    ],
                }],
                pic_list: Vec::new(),
            },
        };
        let events = extract_hoyo_events(HoyoGame::Ys, resp, 1_796_947_200, false);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].category, HoyoCategory::Bp);

        let null_resp: AnnResp = serde_json::from_str(
            r#"{"retcode": 0, "message": null, "data": {"list": null, "pic_list": null}}"#,
        )
        .unwrap();
        assert_eq!(null_resp.retcode, 0);
        assert!(extract_hoyo_events(HoyoGame::Ys, null_resp, 1_796_947_200, false).is_empty());

        let item_null: AnnResp = serde_json::from_str(
            r#"{"retcode": 0, "message": "ok", "data": {"list": [{"list": [{"ann_id": null, "title": null, "subtitle": null, "start_time": null, "end_time": "2026-12-30 00:00:00", "tag_label": null}]}]}}"#,
        )
        .unwrap();
        assert!(extract_hoyo_events(HoyoGame::Ys, item_null, 1_796_947_200, false).is_empty());
    }
}
