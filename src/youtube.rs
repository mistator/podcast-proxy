use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, PoisonError};
use chrono::DateTime;
use anyhow::anyhow;
use derive_more::{Deref, DerefMut};
use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use url::Url;
use yt_dlp::{Downloader, VideoSelection};
use crate::cache::Cache;
use crate::feed::{Channel, Enclosure, Feed, Guid, ITunesImage, Item};
use crate::grabbers::Grabber;

/// Playlist or channel tab as returned by `yt-dlp -J --flat-playlist`.
#[derive(Deserialize)]
struct YtPlaylist {
    title: String,
    description: Option<String>,
    channel: Option<String>,
    webpage_url: Option<Url>,
    #[serde(default)]
    thumbnails: Vec<YtThumbnail>,
    #[serde(default)]
    entries: Vec<YtItem>,
}

#[derive(Deserialize)]
struct YtItem {
    id: String,
    title: Option<String>,
    channel: Option<String>,
    duration: Option<f64>,
    /// Approximate (from "2 weeks ago"), only used until the exact one is fetched
    timestamp: Option<i64>,
    live_status: Option<String>,
    availability: Option<String>,
    #[serde(default)]
    thumbnails: Vec<YtThumbnail>,
}

impl YtItem {
    /// Whether the video can be played now: not an upcoming premiere, a live stream or a
    /// private, deleted or paid video.
    fn is_playable(&self) -> bool {
        let live = matches!(self.live_status.as_deref(), Some("is_upcoming" | "is_live" | "post_live"));
        let restricted = matches!(
            self.availability.as_deref(),
            Some("private" | "needs_auth" | "subscriber_only" | "premium_only")
        );
        let removed = matches!(self.title.as_deref(), Some("[Private video]" | "[Deleted video]"));
        !live && !restricted && !removed
    }
}

/// The fields used from `yt-dlp -j <video>`, which the flat playlist doesn't have.
#[derive(Clone, Deserialize, Serialize)]
struct YtVideo {
    id: String,
    timestamp: Option<i64>,
    description: Option<String>,
}

#[derive(Deserialize)]
struct YtThumbnail {
    url: Url,
}

/// yt-dlp processes used to fetch per-video data.
const VIDEO_FETCH_PROCESSES: usize = 4;

/// Video ids claimed in the in-flight set, released when dropped: once their fetch ends, or
/// if it panics.
struct InFlightIds {
    ids: Vec<String>,
    in_flight: Arc<Mutex<HashSet<String>>>,
}

impl Drop for InFlightIds {
    fn drop(&mut self) {
        // a panicking fetch thread may have poisoned the lock: release the ids anyway
        let mut in_flight = self.in_flight.lock().unwrap_or_else(PoisonError::into_inner);
        for id in &self.ids {
            in_flight.remove(id);
        }
    }
}

#[derive(Clone, Deref, DerefMut)]
pub struct YouTube {
    #[deref]
    #[deref_mut]
    downloader: Downloader,
    cache: Arc<Cache>,
    in_flight: Arc<Mutex<HashSet<String>>>,
}

impl YouTube {
    pub async fn new() -> anyhow::Result<Self> {
        log::debug!("[YT-new] creating YT instance");
        let libraries_cache = Cache::new("libraries")?;
        let output_cache = Cache::new("output")?;

        log::debug!("[YT-new] downloading binaries for yt-dlp");
        let downloader = Downloader::with_new_binaries(
            libraries_cache.dir(), output_cache.dir()
        )
            .await?
            .build()
            .await?;

        Ok(Self {
            downloader,
            cache: Arc::new(Cache::new("youtube")?),
            in_flight: Arc::new(Mutex::new(HashSet::new())),
        })
    }

    /// Fetches, in a background thread, the per-video data of `ids` not already being fetched.
    fn fetch_videos(&self, ids: impl Iterator<Item = String>) {
        // claim the ids that are neither cached nor being fetched by an earlier call
        let missing = {
            let mut in_flight = self.in_flight.lock().unwrap_or_else(PoisonError::into_inner);
            InFlightIds {
                ids: ids
                    .filter(|id| !self.cache.contains(id).unwrap_or(false))
                    .filter(|id| in_flight.insert(id.clone()))
                    .collect(),
                in_flight: self.in_flight.clone(),
            }
        };

        if missing.ids.is_empty() {
            return;
        }

        log::debug!("[YT-videos] fetching {} videos", missing.ids.len());

        let yt_dlp = self.libraries().youtube.clone();
        let cache = self.cache.clone();

        std::thread::spawn(move || {
            // one yt-dlp process per chunk, to run a few at once without paying its startup per video
            std::thread::scope(|scope| {
                for chunk in missing.ids.chunks(missing.ids.len().div_ceil(VIDEO_FETCH_PROCESSES)) {
                    scope.spawn(|| {
                        if let Err(err) = Self::fetch_video_chunk(&yt_dlp, chunk, &cache) {
                            log::warn!("[YT-videos] fetch failed: {err}");
                        }
                    });
                }
            });
            log::debug!("[YT-videos] done fetching {} videos", missing.ids.len());
            // dropping `missing` releases the ids, fetched or not, so failed ones can be retried
        });
    }

    fn fetch_video_chunk(yt_dlp: &PathBuf, ids: &[String], cache: &Cache) -> anyhow::Result<()> {
        let mut child = Command::new(yt_dlp)
            .args(["-j", "--skip-download", "--no-warnings", "--ignore-errors"])
            .args(ids.iter().map(|id| format!("https://www.youtube.com/watch?v={id}")))
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;

        // yt-dlp prints a line per video as it goes: store each right away
        let stdout = child.stdout.take().ok_or(anyhow!("no stdout"))?;
        for line in BufReader::new(stdout).lines() {
            match serde_json::from_str::<YtVideo>(&line?) {
                Ok(video) => { cache.set(video.id.clone().as_str(), &video).ok(); },
                Err(err) => log::warn!("[YT-videos] could not parse yt-dlp output: {err}"),
            }
        }

        child.wait()?;
        Ok(())
    }
}

/// Hosts of YouTube URLs: the site, its mobile and music versions, and short links.
const YOUTUBE_HOSTS: [&str; 5] = ["youtube.com", "www.youtube.com", "m.youtube.com", "music.youtube.com", "youtu.be"];

/// Whether `url` is a YouTube URL, on any of [`YOUTUBE_HOSTS`].
pub fn is_youtube_url(url: &Url) -> bool {
    url.domain().is_some_and(|domain| YOUTUBE_HOSTS.contains(&domain))
}

/// Channel tabs that list videos. Other tabs, or none, use `videos`.
const CHANNEL_TABS: [&str; 3] = ["videos", "streams", "shorts"];
/// Most videos listed in a channel feed: the newest ones, as channels list newest first.
const CHANNEL_MAX_VIDEOS: usize = 1000;

/// What yt-dlp lists for a feed.
#[derive(Debug, PartialEq)]
struct FeedSource {
    url: String,
    /// Most videos to list, from the top; `None` for all.
    max_videos: Option<usize>,
}

/// The source of a feed: the playlist for a URL with a `list` parameter, such as a playlist or
/// a video in one, or a channel's video tab for a channel URL (`/@handle`, `/channel/<id>`,
/// `/c/<name>`, `/user/<name>`), as a bare channel lists its tabs, not videos. Channels are
/// limited to their newest [`CHANNEL_MAX_VIDEOS`] videos.
fn feed_source(url: &Url) -> anyhow::Result<FeedSource> {
    if let Some((_, list_id)) = url.query_pairs().find(|(key, _)| key == "list") {
        return Ok(FeedSource {
            url: format!("https://www.youtube.com/playlist?list={list_id}"),
            max_videos: None,
        });
    }

    let segments: Vec<&str> = url.path_segments()
        .map(|segments| segments.filter(|s| !s.is_empty()).collect())
        .unwrap_or_default();
    let (channel, rest) = match segments.as_slice() {
        [handle, rest @ ..] if handle.starts_with('@') => (handle.to_string(), rest),
        [kind @ ("channel" | "c" | "user"), name, rest @ ..] => (format!("{kind}/{name}"), rest),
        _ => return Err(anyhow!("not a playlist or channel url")),
    };
    let tab = rest.first().copied().filter(|tab| CHANNEL_TABS.contains(tab)).unwrap_or("videos");

    Ok(FeedSource {
        url: format!("https://www.youtube.com/{channel}/{tab}"),
        max_videos: Some(CHANNEL_MAX_VIDEOS),
    })
}

fn rfc2822(timestamp: i64) -> Option<String> {
    DateTime::from_timestamp(timestamp, 0).map(|date| date.to_rfc2822())
}

impl Grabber for YouTube {
    async fn make_feed(&self, url: &Url, public_url: &Url) -> anyhow::Result<Feed> {
        if !is_youtube_url(url) {
            return Err(anyhow!("invalid url received"));
        }

        let source = feed_source(url)?;
        let source_url = source.url.clone();
        let yt_dlp = self.libraries().youtube.clone();

        let output = actix_web::web::block(move || {
            let mut command = Command::new(yt_dlp);
            command.args(["-J", "--flat-playlist", "--no-warnings", "--extractor-args", "youtubetab:approximate_date"]);
            if let Some(max) = source.max_videos {
                command.args(["--playlist-end", &max.to_string()]);
            }
            command.arg(source.url).output()
        }).await??;
        if !output.status.success() {
            return Err(anyhow!("yt-dlp failed: {}", String::from_utf8_lossy(&output.stderr).trim()));
        }
        let mut feed = serde_json::from_slice::<YtPlaylist>(&output.stdout)?;
        feed.entries.retain(YtItem::is_playable);
        // yt-dlp lists thumbnails from worst to best (for a channel, the last is its avatar)
        let image = feed.thumbnails.last().map(|t| t.url.clone());
        // videos in a channel tab don't name their channel
        let channel_name = feed.channel.clone();

        // dates and descriptions aren't in the playlist: what isn't fetched yet will be on a later refresh
        self.fetch_videos(feed.entries.iter().map(|item| item.id.clone()));

        Ok(Feed {
            version: "2.0".to_string(),
            channel: Channel {
                title: feed.title.clone(),
                itunes_title: Some(feed.title),
                link: match feed.webpage_url {
                    Some(link) => link,
                    None => Url::parse(&source_url)?,
                },
                atom_link: None,
                description: feed.description.unwrap_or_default(),
                itunes_type: None,
                language: None,
                copyright: None,
                managing_editor: None,
                web_master: None,
                author: feed.channel,
                owner: None,
                pub_date: None,
                last_build_date: None,
                category: None,
                itunes_categories: vec![],
                generator: None,
                docs: None,
                cloud: None,
                ttl: None,
                image: None,
                itunes_image: image.map(|value| ITunesImage { value }),
                rating: None,
                text_input: None,
                skip_hours: vec![],
                items: feed.entries.into_iter().map(|item| {
                    let url = Url::parse(format!("{}item/youtube/{}", public_url.to_string(), item.id).as_str())
                        .unwrap();
                    let video = self.cache.get::<YtVideo>(&item.id).unwrap_or(None);

                    Item {
                        title: item.title.clone(),
                        itunes_title: item.title,
                        season: None,
                        episode: None,
                        episode_type: None,
                        link: Some(url.clone()),
                        description: video.clone().and_then(|v| v.description),
                        author: item.channel.or_else(|| channel_name.clone()),
                        categories: vec![],
                        comments: None,
                        enclosure: Some(Enclosure {
                            url,
                            length: 0,
                            mime_type: "audio/mpeg".to_string(),
                        }),
                        guid: Some(Guid { is_perma_link: false, value: format!("yt:video:{}", item.id) }),
                        pub_date: video.and_then(|v| v.timestamp).or(item.timestamp).and_then(rfc2822),
                        source: None,
                        duration: item.duration.map(|d| (d as u64).to_string()),
                        image: item.thumbnails.last().map(|t| ITunesImage {
                            value: t.url.clone(),
                        }),
                        explicit: None,
                        block: None,
                    }
                }).collect(),
                explicit: None,
                itunes_block: None,
                itunes_complete: None,
            },
        })
    }

    async fn get_item_url(&self, id: &String) -> anyhow::Result<Url> {
        let video_url = format!("https://www.youtube.com/watch?v={}", id);

        let info = self.fetch_video_infos(video_url).await?;
        let audio_format = info.best_audio_format().ok_or(anyhow!("no audio url found"))?;
        let url = audio_format.url()?;

        Url::parse(url.as_str()).map_err(anyhow::Error::from)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_feed_source() {
        let source = |url: &str| feed_source(&Url::parse(url).unwrap()).ok().map(|s| s.url);
        let some = |url: &str| Some(url.to_string());
        let max_videos = |url: &str| feed_source(&Url::parse(url).unwrap()).unwrap().max_videos;

        assert_eq!(max_videos("https://www.youtube.com/playlist?list=PL1"), None);
        assert_eq!(max_videos("https://www.youtube.com/@NASA"), Some(CHANNEL_MAX_VIDEOS));

        assert_eq!(source("https://www.youtube.com/playlist?list=PL1"), some("https://www.youtube.com/playlist?list=PL1"));
        assert_eq!(source("https://www.youtube.com/watch?v=abc&list=PL1"), some("https://www.youtube.com/playlist?list=PL1"));
        assert_eq!(source("https://www.youtube.com/@NASA"), some("https://www.youtube.com/@NASA/videos"));
        assert_eq!(source("https://www.youtube.com/@NASA/"), some("https://www.youtube.com/@NASA/videos"));
        assert_eq!(source("https://www.youtube.com/@NASA/streams"), some("https://www.youtube.com/@NASA/streams"));
        assert_eq!(source("https://www.youtube.com/@NASA/featured"), some("https://www.youtube.com/@NASA/videos"));
        assert_eq!(source("https://www.youtube.com/channel/UC123/shorts"), some("https://www.youtube.com/channel/UC123/shorts"));
        assert_eq!(source("https://www.youtube.com/c/Name"), some("https://www.youtube.com/c/Name/videos"));
        assert_eq!(source("https://www.youtube.com/user/name/videos"), some("https://www.youtube.com/user/name/videos"));
        assert_eq!(source("https://www.youtube.com/watch?v=abc"), None);
        assert_eq!(source("https://www.youtube.com/channel"), None);
        assert_eq!(source("https://www.youtube.com/"), None);

        // other hosts give the same sources
        assert_eq!(source("https://youtube.com/@NASA"), some("https://www.youtube.com/@NASA/videos"));
        assert_eq!(source("https://m.youtube.com/@NASA/streams"), some("https://www.youtube.com/@NASA/streams"));
        assert_eq!(source("https://music.youtube.com/playlist?list=PL1"), some("https://www.youtube.com/playlist?list=PL1"));
        assert_eq!(source("https://youtu.be/abc?list=PL1&si=x"), some("https://www.youtube.com/playlist?list=PL1"));
        assert_eq!(source("https://youtu.be/abc"), None);
    }

    #[test]
    fn recognizes_youtube_urls() {
        let youtube = |url: &str| is_youtube_url(&Url::parse(url).unwrap());

        for url in ["https://youtube.com/@a", "https://www.youtube.com/@a", "http://m.youtube.com/@a",
                    "https://music.youtube.com/playlist?list=PL1", "https://youtu.be/abc", "https://WWW.YouTube.com/@a"] {
            assert!(youtube(url), "{url} rejected");
        }
        for url in ["https://www.ivoox.com/a", "https://notyoutube.com/@a", "https://youtube.com.evil.com/@a"] {
            assert!(!youtube(url), "{url} accepted");
        }
    }

    #[actix_web::test]
    async fn test() {
        let youtube = YouTube::new().await.unwrap();
        let feed = youtube.make_feed(
            &Url::parse("https://www.youtube.com/watch?v=mStOFBvToUI&list=PLzuFY9Ixj9Z6nf7z6t5YmPDTLBgksk8Ts").unwrap(),
            &Url::parse("http://localhost:8080/").unwrap(),
        ).await.unwrap();

        assert_eq!(feed.version, "2.0");
        assert!(feed.channel.items.len() > 15, "expected the whole playlist, not just the last 15");
        assert!(feed.channel.itunes_image.is_some(), "missing playlist image");
        assert!(feed.channel.items.iter().all(|item| item.image.is_some()), "items missing thumbnails")
    }
}