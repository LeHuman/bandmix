// https://github.com/pombadev/sunny/blob/8643b3c030c3ddc310111dda9c607108317b6140/src/lib/spider.rs#L132

use anyhow::{Ok, Result};
use html_escape::decode_html_entities;
use scraper::{Html, Selector};
use std::collections::BTreeMap;
use std::sync::{Arc, LazyLock};
use tracing::{trace, warn};
use url::Url;

use super::super::http_client::HTTPClient;
use super::models::{Album, Track};

static CLIENT: LazyLock<HTTPClient> = LazyLock::new(HTTPClient::from_bandcamp_defaults);

/// Parse data from the node: `document.querySelector('script[data-tralbum]')`
fn scrape_by_data_tralbum(dom: &Html) -> Option<Album> {
    let selector = Selector::parse("script[data-tralbum]").ok()?;
    let element = dom.select(&selector).next()?;

    let mut album = Album::default();

    if let Some(val) = element.value().attr("data-embed") {
        let data = gjson::get(val.trim(), "@this");
        album.id = data
            .get("tralbum_param.value")
            .to_string()
            .parse::<u32>()
            .unwrap_or(0);
        album.artist = Arc::from(data.get("artist").to_string());
        album.name = Arc::from(data.get("album_title").to_string());
    }

    if let Some(val) = element.value().attr("data-tralbum") {
        let data = gjson::get(val.trim(), "@this");
        if album.name.is_empty() {
            album.name = Arc::from(data.get("current.title").to_string());
        }
        album.release_date = Arc::from(data.get("album_release_date").to_string());
        album.tracks = data
            .get("trackinfo")
            .array()
            .iter()
            .enumerate()
            .filter_map(|(index, item)| {
                let id = item.get("track_id").to_string().parse::<u32>().ok()?;
                Some((
                    id,
                    Track {
                        id,
                        num: (index + 1) as i32,
                        name: Arc::from(item.get("title").to_string()),
                        url: Arc::from(item.get("file.mp3-128").to_string()),
                        // lyrics: None,
                        album_id: album.id,
                    },
                ))
            })
            .collect();
    }

    if album.id == 0 {
        warn!("Album {} has an id of 0", &album.name);
    }

    Some(album)
}

fn find_track_album_by_name(dom: &Html, track_name: &gjson::Value) -> Option<Album> {
    trace!("Searching for track by name {}", track_name);
    scrape_by_data_tralbum(dom)
}

/// Parse data from the node: `document.querySelector('script[type="application/ld+json"]')`
fn scrape_by_application_ld_json(dom: &Html) -> Option<Album> {
    let selector = Selector::parse("script[type='application/ld+json']").ok()?;
    let element = dom.select(&selector).next()?;

    let json = element.inner_html();
    let json = json.as_str();

    if !gjson::valid(json) {
        return None;
    }

    let mut album = Album::default();

    let item = gjson::get(json, "@this");

    // println!("{}", item);

    album.name = Arc::from(item.get("name").to_string());
    album.url = Arc::from(item.get("mainEntityOfPage").to_string()); // Use @id instead?
    album.id = item
        .get("albumRelease.#(additionalProperty.#(value=a)).additionalProperty.#(name=item_id).value")
        .to_string()
        .parse::<u32>()
        .ok()?;
    album.featured_track_num = item
        .get("additionalProperty.#(name=featured_track_num).value")
        .to_string()
        .parse::<i32>()
        .ok();

    let tags = item
        .get("keywords")
        .array()
        .iter()
        .filter_map(|tag| {
            let tag = tag.str().trim();

            if tag.is_empty() {
                None
            } else {
                Some(tag)
            }
        })
        .collect::<Vec<_>>()
        .join(", ");

    album.tags = Some(Arc::from(tags));
    album.release_date = Arc::from(item.get("datePublished").to_string());
    album.album_art_url = Some(Arc::from(item.get("image").to_string()));
    album.artist = Arc::from(item.get("byArtist.name").to_string());
    album.artist_art_url = Some(Arc::from(item.get("byArtist.image").to_string()));

    let tracks = item.get("track.itemListElement");

    const FILE_PATH: &str = "additionalProperty.#(name=file_mp3-128).value";
    const TRACK_ID: &str = "additionalProperty.#(name=track_id).value";

    let mut tralbum_album = None;

    // case when current url is just a track
    album.tracks = if tracks.array().is_empty() {
        let mut url = decode_html_entities(&item.get(FILE_PATH).to_string()).to_string();
        let track_id = item.get(TRACK_ID).to_string().parse().ok()?;
        let track_name = item.get("name");

        if url.is_empty() {
            tralbum_album = tralbum_album.or(find_track_album_by_name(dom, &track_name));
            if let Some(tralbum_album) = &tralbum_album {
                let track_url = tralbum_album.tracks.iter().find_map(|(_id, inner_track)| {
                    if inner_track.name.as_ref() == track_name.str() {
                        Some(inner_track.url.clone())
                    } else {
                        None
                    }
                });
                if let Some(track_url) = track_url {
                    url = track_url.to_string();
                } else {
                    // no url is found for the track's file
                    warn!("No downloadable url found for '{}', skipping.", &track_name);
                    return None;
                }
            } else {
                warn!("No downloadable url found for '{}', skipping.", &track_name);
                return None;
            }
        }

        BTreeMap::from([(
            track_id,
            Track {
                id: track_id,
                num: 1,
                name: Arc::from(track_name.to_string().replace('/', ":")),
                url: Arc::from(url),
                // lyrics: None,
                album_id: album.id,
            },
        )])
    } else {
        // case when current url is an album

        let mut retval = BTreeMap::<u32, Track>::new();

        for track in tracks.array() {
            let mut url = track.get(&("item.".to_owned() + FILE_PATH)).to_string();
            let track_id = track
                .get(&("item.".to_owned() + TRACK_ID))
                .to_string()
                .parse()
                .ok()?;

            if url.is_empty() {
                let track_name = track.get("item.name");
                tralbum_album = tralbum_album.or(find_track_album_by_name(dom, &track_name));
                if let Some(tralbum_album) = &tralbum_album {
                    let track_url = tralbum_album.tracks.iter().find_map(|(_id, inner_track)| {
                        if inner_track.name.as_ref() == track_name.str() {
                            Some(inner_track.url.clone())
                        } else {
                            None
                        }
                    });
                    if let Some(track_url) = track_url {
                        url = track_url.to_string();
                    } else {
                        // no url is found for the track's file
                        warn!("No downloadable url found for '{}', skipping.", &track_name);
                        continue;
                    }
                } else {
                    warn!("No downloadable url found for '{}', skipping.", &track_name);
                    continue;
                }
            }

            let name = decode_html_entities(&track.get("item.name").to_string()).replace('/', ":");
            let name = String::from(html_escape::decode_html_entities(&name));

            retval.insert(
                track_id,
                Track {
                    id: track_id,
                    num: track.get("position").i32(),
                    name: Arc::from(name),
                    url: Arc::from(decode_html_entities(&url).to_string()),
                    // lyrics: Some(track.get("item.recordingOf.lyrics.text").to_string()),
                    album_id: album.id,
                },
            );
        }
        retval
    };

    album.name = Arc::from(html_escape::decode_html_entities(&album.name));
    album.artist = Arc::from(html_escape::decode_html_entities(&album.artist));

    Some(album)
}

/// Facade for `scrape_by_*` methods.
/// Calls `scrape_by_application_ld_json` or `scrape_by_data_tralbum` internal methods if first fails.
fn get_album(dom: &Html) -> Option<Album> {
    scrape_by_application_ld_json(dom).or_else(|| scrape_by_data_tralbum(dom))
}

/// Get [`Html`] of a page.
async fn fetch_html_async(url: &str) -> Result<Html> {
    let url = Url::parse(url)?;

    let result = CLIENT.fetch_async(url).await?;
    let body = String::from_utf8(result)?;

    Ok(Html::parse_document(body.as_ref()))
}

pub async fn fetch_album_result(url: &str) -> Result<Album> {
    let html = fetch_html_async(url).await?;
    get_album(&html).ok_or_else(|| anyhow::anyhow!("Failed to parse album from {url}"))
}

#[test]
fn get_album_reads_json_ld_album_and_track() {
    let html = Html::parse_document(
        r#"<script type="application/ld+json">
        {
            "name": "Example Album",
            "byArtist": {"name": "Example Artist"},
            "albumRelease": [{"additionalProperty": [
                {"name": "item_type", "value": "a"},
                {"name": "item_id", "value": "42"}
            ]}],
            "track": {"itemListElement": [{"position": 1, "item": {
                "name": "Track One",
                "additionalProperty": [
                    {"name": "track_id", "value": "901"},
                    {"name": "file_mp3-128", "value": "https://example.test/track.mp3"}
                ]
            }}]}
        }
        </script>"#,
    );

    let album = get_album(&html).unwrap();
    assert_eq!(album.id, 42);
    assert_eq!(album.name.as_ref(), "Example Album");
    assert_eq!(album.artist.as_ref(), "Example Artist");
    let track = &album.tracks[&901];
    assert_eq!(track.album_id, album.id);
    assert_eq!(track.num, 1);
    assert_eq!(track.url.as_ref(), "https://example.test/track.mp3");
}

#[test]
fn get_album_falls_back_when_json_ld_missing_and_ignores_attr_order() {
    let html = Html::parse_document(
        r#"<html><head></head><body>
        <script
            data-tralbum='{"current":{"title":"Fall Back"},"album_release_date":"2026","trackinfo":[{"track_id":901,"title":"Track One","file":{"mp3-128":"https://example.test/1.mp3"}},{"track_id":"bad","title":"Broken","file":{"mp3-128":"https://example.test/2.mp3"}}]}'
            data-embed='{"tralbum_param":{"value":42},"artist":"Artist","album_title":"Embed Title"}'
        ></script>
        </body></html>"#,
    );
    let album = get_album(&html).expect("fallback should parse without JSON-LD");
    assert_eq!(album.id, 42);
    assert_eq!(album.name.as_ref(), "Embed Title");
    assert_eq!(album.artist.as_ref(), "Artist");
    assert_eq!(album.tracks.len(), 1);
    let track = album.tracks.get(&901).expect("valid track preserved");
    assert_eq!(track.album_id, 42);
    assert_eq!(track.num, 1);
}
