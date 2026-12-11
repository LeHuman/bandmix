#![allow(non_camel_case_types, unreachable_patterns)]
use super::super::http_client::HTTPClient;
use std::collections::HashMap;
use std::sync::LazyLock;
use url::Url;

pub struct Api<'a> {
    base_url: &'a str,
    client: LazyLock<HTTPClient>,
}

pub static DISCOVER_API: Api = Api {
    base_url: "https://bandcamp.com/api/discover/3",
    client: LazyLock::new(HTTPClient::from_bandcamp_defaults),
};

#[derive(Clone, Default)]
pub struct Function {
    name: String,
    parameters: HashMap<String, String>,
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Default, strum::EnumIter, strum::EnumString, strum::Display,
)]
pub enum Genre {
    #[default]
    all,
    electronic,
    rock,
    metal,
    alternative,
    #[strum(
        to_string = "hip-hop-rap",
        serialize = "hip-hop-rap",
        serialize = "hip-hop/rap"
    )]
    hip_hop_rap,
    experimental,
    punk,
    folk,
    pop,
    ambient,
    soundtrack,
    world,
    jazz,
    acoustic,
    funk,
    #[strum(to_string = "r-b-soul", serialize = "r-b-soul", serialize = "r&b/soul")]
    r_b_soul,
    devotional,
    classical,
    reggae,
    podcasts,
    country,
    #[strum(
        to_string = "spoken-word",
        serialize = "spoken-word",
        serialize = "spoken word"
    )]
    spoken_word,
    comedy,
    blues,
    kids,
    audiobooks,
    latin,
}

impl Genre {
    pub(crate) const fn slug(self) -> &'static str {
        match self {
            Self::all => "all",
            Self::electronic => "electronic",
            Self::rock => "rock",
            Self::metal => "metal",
            Self::alternative => "alternative",
            Self::hip_hop_rap => "hip-hop-rap",
            Self::experimental => "experimental",
            Self::punk => "punk",
            Self::folk => "folk",
            Self::pop => "pop",
            Self::ambient => "ambient",
            Self::soundtrack => "soundtrack",
            Self::world => "world",
            Self::jazz => "jazz",
            Self::acoustic => "acoustic",
            Self::funk => "funk",
            Self::r_b_soul => "r-b-soul",
            Self::devotional => "devotional",
            Self::classical => "classical",
            Self::reggae => "reggae",
            Self::podcasts => "podcasts",
            Self::country => "country",
            Self::spoken_word => "spoken-word",
            Self::comedy => "comedy",
            Self::blues => "blues",
            Self::kids => "kids",
            Self::audiobooks => "audiobooks",
            Self::latin => "latin",
        }
    }

    pub(crate) const fn label(self) -> Option<&'static str> {
        match self {
            Self::all => None,
            Self::electronic => Some("Electronic"),
            Self::rock => Some("Rock"),
            Self::metal => Some("Metal"),
            Self::alternative => Some("Alternative"),
            Self::hip_hop_rap => Some("Hip-hop/Rap"),
            Self::experimental => Some("Experimental"),
            Self::punk => Some("Punk"),
            Self::folk => Some("Folk"),
            Self::pop => Some("Pop"),
            Self::ambient => Some("Ambient"),
            Self::soundtrack => Some("Soundtrack"),
            Self::world => Some("World"),
            Self::jazz => Some("Jazz"),
            Self::acoustic => Some("Acoustic"),
            Self::funk => Some("Funk"),
            Self::r_b_soul => Some("R&B/Soul"),
            Self::devotional => Some("Devotional"),
            Self::classical => Some("Classical"),
            Self::reggae => Some("Reggae"),
            Self::podcasts => Some("Podcasts"),
            Self::country => Some("Country"),
            Self::spoken_word => Some("Spoken word"),
            Self::comedy => Some("Comedy"),
            Self::blues => Some("Blues"),
            Self::kids => Some("Kids"),
            Self::audiobooks => Some("Audiobooks"),
            Self::latin => Some("Latin"),
        }
    }

    pub(crate) const fn alias(self) -> Option<&'static str> {
        match self {
            Self::hip_hop_rap => Some("hip-hop/rap"),
            Self::r_b_soul => Some("r&b/soul"),
            Self::spoken_word => Some("spoken word"),
            _ => None,
        }
    }

    pub(crate) fn filter_slugs() -> &'static [&'static str] {
        use strum::IntoEnumIterator;
        static SLUGS: LazyLock<Vec<&'static str>> = LazyLock::new(|| {
            Genre::iter()
                .filter(|genre| *genre != Genre::all)
                .map(Genre::slug)
                .collect()
        });
        &SLUGS
    }
}

#[derive(Debug, PartialEq, Default, strum::EnumString, strum::Display)]
pub enum DiscoveryType {
    #[default]
    top,
    new,
    rec,
}

#[derive(Debug, PartialEq, Default, strum::EnumString, strum::Display)]
pub enum RecommendedType {
    #[default]
    most,
    latest,
}

#[derive(Debug, PartialEq, Default, strum::EnumString, strum::Display)]
pub enum Format {
    #[default]
    all,
    digital,
    vinyl,
    cd,
    cassette,
}

impl Function {
    fn update(&mut self, key: String, val: String) {
        if self.parameters.contains_key(&key) {
            self.parameters.insert(key.to_string(), val.to_string());
        } else {
            eprintln!("Key not found in Function {key}");
        }
    }

    pub fn update_get_web_page(&mut self, page: u32) {
        self.update(String::from("p"), page.to_string());
    }

    pub fn get_web(
        page: u32,
        genre: Option<Genre>,
        discovery_type: Option<DiscoveryType>,
        format: Option<Format>,
        recommended_type: Option<RecommendedType>,
    ) -> Self {
        let discovery_type = discovery_type.unwrap_or_default();
        let mut func = Function {
            name: String::from("get_web"),
            parameters: HashMap::from([
                (String::from("g"), genre.unwrap_or_default().to_string()),
                (String::from("s"), discovery_type.to_string()),
                (String::from("p"), page.to_string()),
                (String::from("gn"), 0.to_string()), // TODO: What is 'gn' for get_web for?
                (String::from("f"), format.unwrap_or_default().to_string()),
                (String::from("w"), 0.to_string()), // NOTE: Appended when no sub-genre is attached
                                                    // (String::from("t"), "death-metal".to_string()), // NOTE: Appended with a sub-genre attached
            ]),
        };

        if discovery_type == DiscoveryType::rec {
            func.parameters.insert(
                String::from("r"),
                recommended_type.unwrap_or_default().to_string(),
            );
        }

        func
    }
}

impl Api<'_> {
    pub fn build_query(&self, func: &Function) -> Result<Url, Box<dyn std::error::Error>> {
        let mut url = Url::parse(self.base_url)?;

        if let Ok(mut segments) = url.path_segments_mut() {
            segments.extend([func.name.clone()]);
        } else {
            Err("Failed to extend onto url")?;
        }

        let mut pairs = url.query_pairs_mut();
        pairs.extend_pairs(func.parameters.iter());
        // for (key, value) in &func.parameters {
        //     pairs.append_pair(key, value);
        // }
        let url = pairs.finish();

        Ok(url.to_owned())
    }

    pub async fn request_async(
        &self,
        url: Url,
    ) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
        let body = self.client.fetch_async(url).await?;

        let json = String::from_utf8(body)?;
        if !gjson::valid(&json) {
            return Err("Failed to get valid json".into());
        }

        Ok(json)
    }
}

#[tokio::test]
async fn test_query_request() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/api/discover/3", listener.local_addr().unwrap());
    let api = Api {
        base_url: &base,
        client: LazyLock::new(HTTPClient::from_bandcamp_defaults),
    };
    let body = r#"{"items":[]}"#;
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = [0; 4096];
        let mut len = 0;
        while len < request.len() {
            let n = socket.read(&mut request[len..]).await.unwrap();
            if n == 0 {
                break;
            }
            len += n;
            if request[..len].windows(4).any(|bytes| bytes == b"\r\n\r\n") {
                break;
            }
        }
        assert!(request[..len].starts_with(b"GET /api/discover/3/get_web?"));
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        socket.write_all(response.as_bytes()).await.unwrap();
    });

    let url = api
        .build_query(&Function::get_web(2, Some(Genre::rock), None, None, None))
        .unwrap();
    assert!(url
        .query_pairs()
        .any(|(key, value)| key == "p" && value == "2"));
    assert!(url
        .query_pairs()
        .any(|(key, value)| key == "g" && value == "rock"));
    assert_eq!(api.request_async(url).await.unwrap(), body);
    server.await.unwrap();
}
