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

/// Playlist as returned by `yt-dlp -J --flat-playlist`.
#[derive(Deserialize)]
struct YtPlaylist {
    id: String,
    title: String,
    description: Option<String>,
    channel: Option<String>,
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
        if let Some(dir) = ProjectDirs::from("", "", "feed") {
            let dir = dir.cache_dir();
            log::debug!("[YT-new] found cache dir: {:?}", dir);

            let libraries_dir = dir.join("libraries");
            let output_dir = dir.join("output");

            fs::create_dir_all(&libraries_dir)?;
            fs::create_dir_all(&output_dir)?;

            log::debug!("[YT-new] downloading binaries for yt-dlp");
            let downloader = Downloader::with_new_binaries(libraries_dir, output_dir)
                .await?
                .build()
                .await?;

            Ok(Self {
                downloader,
                cache: Arc::new(Cache::new()?),
                in_flight: Arc::new(Mutex::new(HashSet::new())),
            })
        } else { Err(anyhow!("could not create cache directroy")) }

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

fn rfc2822(timestamp: i64) -> Option<String> {
    DateTime::from_timestamp(timestamp, 0).map(|date| date.to_rfc2822())
}

impl Grabber for YouTube {
    async fn make_feed(&self, url: &Url, public_url: &Url) -> anyhow::Result<Feed> {
        if url.domain() != Some("www.youtube.com") {
            return Err(anyhow!("invalid url received"));
        }

        let (_, list_id) = url.query_pairs().find(|(key, _)| {
            dbg!(key);
            key == "list"
        })
            .ok_or(anyhow!("invalid url"))?;

        let yt_dlp = self.libraries().youtube.clone();
        let playlist_url = format!("https://www.youtube.com/playlist?list={list_id}");
        let output = actix_web::web::block(move || {
            Command::new(yt_dlp)
                .args(["-J", "--flat-playlist", "--no-warnings", "--extractor-args", "youtubetab:approximate_date"])
                .arg(playlist_url)
                .output()
        }).await??;
        if !output.status.success() {
            return Err(anyhow!("yt-dlp failed: {}", String::from_utf8_lossy(&output.stderr).trim()));
        }
        let mut feed = serde_json::from_slice::<YtPlaylist>(&output.stdout)?;
        feed.entries.retain(YtItem::is_playable);
        // yt-dlp lists thumbnails from worst to best
        let image = feed.thumbnails.last().map(|t| t.url.clone());

        // dates and descriptions aren't in the playlist: what isn't fetched yet will be on a later refresh
        self.fetch_videos(feed.entries.iter().map(|item| item.id.clone()));

        Ok(Feed {
            version: "2.0".to_string(),
            channel: Channel {
                title: feed.title.clone(),
                itunes_title: Some(feed.title),
                link: Url::parse(
                    format!("https://www.youtube.com/playlist?list={}", feed.id).as_str(),
                )?,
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
                        author: item.channel,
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