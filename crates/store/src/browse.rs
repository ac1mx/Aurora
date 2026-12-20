//! Richer store data from Steam's public `IStoreBrowseService` (the same
//! source Steam's own client uses): review scores, tags and trailers.
//! Also game news from `ISteamNews`.

use crate::{Result, StoreClient};
use model::AppId;
use serde::Deserialize;
use std::collections::HashMap;

const API: &str = "https://api.steampowered.com";
const VIDEO: &str = "https://video.akamai.steamstatic.com/store_trailers";
const IMAGES: &str = "https://shared.akamai.steamstatic.com/store_item_assets/steam/apps";
const STORE: &str = "https://store.steampowered.com";

/// Pseudo content descriptor: the developer filled in Steam's "AI Generated
/// Content Disclosure". Never sent to Steam; only used for local filtering.
pub const AI_DISCLOSED: u32 = 1001;
/// Pseudo content descriptor: flagged by the AI Check curators for AI
/// content the store page doesn't disclose (or describes inaccurately).
pub const AI_FLAGGED: u32 = 1002;
/// Steam curators that review games for AI-generated content. Their
/// "Not Recommended" reviews mark undisclosed or misdescribed AI use.
/// steamcommunity.com/groups/AI_Check (a curator holds at most 2000 reviews).
pub const AI_CHECK_CURATORS: [u32; 2] = [45255963, 45505925];

/// True for descriptor ids that exist only in Aurora.
pub fn is_pseudo_descriptor(id: u32) -> bool {
    id == AI_DISCLOSED || id == AI_FLAGGED
}

#[derive(Debug, Clone, Default)]
pub struct Reviews {
    /// "Very Positive", "Mixed", ...
    pub label: String,
    pub percent_positive: u32,
    pub count: u64,
    /// 1 (overwhelmingly negative) to 9 (overwhelmingly positive).
    pub score: u32,
}

#[derive(Debug, Clone)]
pub struct Trailer {
    pub name: String,
    pub thumbnail: String,
    /// Short silent loop (MP4).
    pub micro_mp4: Option<String>,
    /// Full trailer as an HLS playlist (H.264).
    pub hls: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct BrowseInfo {
    pub app_id: AppId,
    pub reviews: Option<Reviews>,
    pub tags: Vec<u32>,
    pub trailers: Vec<Trailer>,
    pub content_descriptors: Vec<u32>,
    /// The developer's "AI Generated Content Disclosure" text, if any.
    pub ai_notes: Option<String>,
}

#[derive(Debug, Clone)]
pub struct NewsItem {
    pub title: String,
    pub url: String,
    pub author: String,
    /// Plain text excerpt.
    pub excerpt: String,
    /// Unix seconds.
    pub date: u64,
    pub feed: String,
}

impl StoreClient {
    /// Review summary, tags and trailers for a batch of apps.
    /// `ai_notes`: also ask for the developer's AI disclosure (a much larger answer).
    pub async fn browse(&self, ids: &[AppId], ai_notes: bool) -> Result<Vec<BrowseInfo>> {
        let input = serde_json::json!({
            "ids": ids.iter().map(|id| serde_json::json!({ "appid": id })).collect::<Vec<_>>(),
            "context": { "language": self.language, "country_code": self.country.to_uppercase() },
            "data_request": { "include_reviews": true, "include_tag_count": 12, "include_trailers": true, "include_extra_details": ai_notes }
        });
        let req = self.http.get(format!("{API}/IStoreBrowseService/GetItems/v1/")).query(&[("input_json", input.to_string())]);
        let resp: Envelope<RawItems> = self.cached_json(req, crate::DETAILS_FOR).await?;
        Ok(resp.response.store_items.into_iter().map(BrowseInfo::from).collect())
    }

    /// App ids the AI Check curators flag as "Not Recommended" for AI content
    /// that the store page doesn't disclose, from all their curator pages.
    pub async fn ai_flagged(&self) -> Result<std::collections::BTreeSet<AppId>> {
        let mut out = std::collections::BTreeSet::new();
        for clan in AI_CHECK_CURATORS {
            let mut start = 0u32;
            // `curations=1` lists only the Not Recommended reviews (~1 page each).
            for _ in 0..20 {
                let url = format!(
                    "{STORE}/curator/{clan}/ajaxgetfilteredrecommendations/render/?query=&start={start}&count=100&tagids=&sort=recent&app_types=&curations=1&reset=false"
                );
                let page: RawCuratorPage =
                    self.http.get(url).timeout(std::time::Duration::from_secs(20)).send().await?.error_for_status()?.json().await?;
                let (flagged, seen) = parse_curator_page(&page.results_html);
                // A partial list would silently replace the full one: fail instead.
                if page.success != 1 || (start == 0 && seen == 0 && page.total_count > 0) {
                    return Err(crate::Error::Unexpected(format!("curator {clan} page {start}: success {}, {seen} reviews", page.success)));
                }
                out.extend(flagged);
                start += seen;
                if seen == 0 || start >= page.total_count {
                    break;
                }
            }
        }
        Ok(out)
    }

    /// Localized names for all store tags.
    pub async fn tag_names(&self) -> Result<HashMap<u32, String>> {
        // In the interface language; English when Steam has no list for it
        // (it answers an unknown language with an empty one) or the request
        // fails, and English names fill any gaps.
        let local = self.tag_list(&self.language).await;
        if self.language == "english" {
            return local;
        }
        let mut names = self.tag_list("english").await.unwrap_or_default();
        match local {
            Ok(l) => names.extend(l),
            Err(e) if names.is_empty() => return Err(e),
            Err(_) => {}
        }
        Ok(names)
    }

    async fn tag_list(&self, language: &str) -> Result<HashMap<u32, String>> {
        let resp: Envelope<RawTags> = self
            .http
            .get(format!("{API}/IStoreService/GetTagList/v1/"))
            .query(&[("language", language)])
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        Ok(parse_tags(resp.response.tags))
    }

    /// How many people are playing a game on Steam right now (Steam's own
    /// count, the one SteamDB charts). `None` when Steam has no count for it.
    pub async fn current_players(&self, id: AppId) -> Result<Option<u32>> {
        #[derive(Deserialize)]
        struct Raw {
            #[serde(default)]
            player_count: Option<u32>,
            #[serde(default)]
            result: i32,
        }
        let resp: Envelope<Raw> = self
            .http
            .get(format!("{API}/ISteamUserStats/GetNumberOfCurrentPlayers/v1/"))
            .query(&[("appid", id.to_string())])
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        Ok(resp.response.player_count.filter(|_| resp.response.result == 1))
    }

    /// Latest news and patch notes for a game.
    pub async fn news(&self, id: AppId, count: u32) -> Result<Vec<NewsItem>> {
        let resp: RawNewsEnvelope = self
            .http
            .get(format!("{API}/ISteamNews/GetNewsForApp/v2/"))
            .query(&[("appid", id.to_string()), ("count", count.to_string()), ("maxlength", "400".into())])
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        Ok(resp
            .appnews
            .newsitems
            .into_iter()
            .map(|n| NewsItem {
                title: n.title,
                url: n.url,
                author: n.author,
                excerpt: crate::html::text(&strip_bbcode(&n.contents)),
                date: n.date,
                feed: n.feedlabel,
            })
            .collect())
    }
}

/// Remove `[tags]` used in Steam announcements.
fn strip_bbcode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut depth = 0;
    for c in s.chars() {
        match c {
            '[' => depth += 1,
            ']' if depth > 0 => depth -= 1,
            _ if depth == 0 => out.push(c),
            _ => {}
        }
    }
    out
}

#[derive(Deserialize)]
struct RawCuratorPage {
    #[serde(default)]
    success: i32,
    #[serde(default)]
    results_html: String,
    #[serde(default)]
    total_count: u32,
}

/// Parses one page of curator recommendations: the app ids reviewed as
/// "Not Recommended", and how many reviews the page held.
fn parse_curator_page(html: &str) -> (Vec<AppId>, u32) {
    let mut flagged = Vec::new();
    let mut seen = 0;
    // Each review is a `recommendation` block: capsule (data-ds-appid) then
    // the verdict class (`color_not_recommended`, `color_informational`, ...).
    for block in html.split("class=\"recommendation\"").skip(1) {
        let Some(id) = block.split("data-ds-appid=\"").nth(1).and_then(|r| r.split('"').next()).and_then(|v| v.parse::<AppId>().ok()) else {
            continue;
        };
        seen += 1;
        if block.contains("color_not_recommended") {
            flagged.push(id);
        }
    }
    (flagged, seen)
}

#[derive(Deserialize)]
struct Envelope<T> {
    response: T,
}

#[derive(Deserialize)]
struct RawItems {
    #[serde(default)]
    store_items: Vec<RawItem>,
}

#[derive(Deserialize)]
struct RawItem {
    #[serde(default)]
    appid: AppId,
    reviews: Option<RawReviews>,
    #[serde(default)]
    tagids: Vec<u32>,
    trailers: Option<RawTrailers>,
    #[serde(default)]
    content_descriptorids: Vec<u32>,
    extra_details: Option<RawExtraDetails>,
}

#[derive(Deserialize)]
struct RawExtraDetails {
    content_survey_ai_notes: Option<String>,
}

#[derive(Deserialize)]
struct RawReviews {
    summary_filtered: Option<RawSummary>,
}

#[derive(Deserialize)]
struct RawSummary {
    #[serde(default)]
    review_count: u64,
    #[serde(default)]
    percent_positive: u32,
    #[serde(default)]
    review_score: u32,
    #[serde(default)]
    review_score_label: String,
}

#[derive(Deserialize)]
struct RawTrailers {
    #[serde(default)]
    highlights: Vec<RawTrailer>,
    #[serde(default)]
    other_trailers: Vec<RawTrailer>,
}

#[derive(Deserialize)]
struct RawTrailer {
    #[serde(default)]
    trailer_name: String,
    #[serde(default)]
    screenshot_full: String,
    #[serde(default)]
    microtrailer: Vec<RawFile>,
    #[serde(default)]
    adaptive_trailers: Vec<RawAdaptive>,
}

#[derive(Deserialize)]
struct RawFile {
    filename: String,
    #[serde(rename = "type", default)]
    kind: String,
}

#[derive(Deserialize)]
struct RawAdaptive {
    cdn_path: String,
    encoding: String,
}

impl From<RawItem> for BrowseInfo {
    fn from(r: RawItem) -> Self {
        let trailers = r
            .trailers
            .map(|t| t.highlights.into_iter().chain(t.other_trailers).collect::<Vec<_>>())
            .unwrap_or_default()
            .into_iter()
            .map(|t| Trailer {
                name: t.trailer_name,
                thumbnail: format!("{IMAGES}/{}", t.screenshot_full),
                micro_mp4: t.microtrailer.iter().find(|f| f.kind == "video/mp4").map(|f| format!("{VIDEO}/{}", f.filename)),
                hls: t.adaptive_trailers.iter().find(|a| a.encoding == "hls_h264").map(|a| format!("{VIDEO}/{}", a.cdn_path)),
            })
            .collect();
        let ai_notes = r.extra_details.and_then(|e| e.content_survey_ai_notes).map(|n| n.trim().to_string()).filter(|n| !n.is_empty());
        BrowseInfo {
            app_id: r.appid,
            reviews: r.reviews.and_then(|r| r.summary_filtered).filter(|s| s.review_count > 0).map(|s| Reviews {
                label: s.review_score_label,
                percent_positive: s.percent_positive,
                count: s.review_count,
                score: s.review_score,
            }),
            tags: r.tagids,
            trailers,
            content_descriptors: r.content_descriptorids,
            ai_notes,
        }
    }
}

#[derive(Deserialize)]
struct RawTags {
    #[serde(default)]
    tags: Vec<RawTag>,
}

#[derive(Deserialize)]
struct RawTag {
    tagid: u32,
    name: String,
}

fn parse_tags(tags: Vec<RawTag>) -> HashMap<u32, String> {
    tags.into_iter().filter(|t| !t.name.trim().is_empty()).map(|t| (t.tagid, t.name)).collect()
}

#[derive(Deserialize)]
struct RawNewsEnvelope {
    appnews: RawNews,
}

#[derive(Deserialize)]
struct RawNews {
    #[serde(default)]
    newsitems: Vec<RawNewsItem>,
}

#[derive(Deserialize)]
struct RawNewsItem {
    #[serde(default)]
    title: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    author: String,
    #[serde(default)]
    contents: String,
    #[serde(default)]
    date: u64,
    #[serde(default)]
    feedlabel: String,
}

#[cfg(test)]
mod tests {
    use super::{BrowseInfo, RawItem, RawTag, parse_curator_page, parse_tags};

    #[test]
    fn reads_ai_disclosure() {
        let with: RawItem = serde_json::from_str(r#"{"appid":1,"extra_details":{"content_survey_ai_notes":" Voices are generated. "}}"#).unwrap();
        let blank: RawItem = serde_json::from_str(r#"{"appid":2,"extra_details":{"content_survey_ai_notes":" "}}"#).unwrap();
        assert_eq!(BrowseInfo::from(with).ai_notes.as_deref(), Some("Voices are generated."));
        assert_eq!(BrowseInfo::from(blank).ai_notes, None);
    }

    #[test]
    fn curator_page_keeps_only_not_recommended() {
        let html = r#"<div class="recommendation" ><a data-ds-appid="10" data-ds-itemkey="App_10"></a><a data-ds-appid="10"></a><span class="color_not_recommended">x</span></div>
<div class="recommendation" ><a data-ds-appid="20"></a><span class="color_informational">y</span></div>"#;
        assert_eq!(parse_curator_page(html), (vec![10], 2));
    }

    #[test]
    fn strips_bbcode() {
        assert_eq!(super::strip_bbcode("[b]Patch[/b] notes [url=x]here[/url]"), "Patch notes here");
    }

    #[test]
    fn drops_blank_tag_names() {
        let map = parse_tags(vec![RawTag { tagid: 19, name: "Action".into() }, RawTag { tagid: 21, name: "  ".into() }]);
        assert_eq!(map.get(&19).map(String::as_str), Some("Action"));
        assert!(!map.contains_key(&21));
    }
}
