use crate::bandcamp::{
    api::{Function, DISCOVER_API},
    models::Album,
    spider,
};
use anyhow::{anyhow, Result};
use std::future::Future;
use std::pin::Pin;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub trait DiscoveryProvider: Send + Sync {
    fn fetch_album_urls<'a>(&'a self, function: &'a Function)
        -> BoxFuture<'a, Result<Vec<String>>>;
    fn fetch_album<'a>(&'a self, url: &'a str) -> BoxFuture<'a, Result<Album>>;
}

pub struct BandcampProvider;

impl DiscoveryProvider for BandcampProvider {
    fn fetch_album_urls<'a>(
        &'a self,
        function: &'a Function,
    ) -> BoxFuture<'a, Result<Vec<String>>> {
        Box::pin(async move {
            let query = DISCOVER_API
                .build_query(function)
                .map_err(|e| anyhow!("Failed to build query: {}", e))?;

            let result = DISCOVER_API
                .request_async(query)
                .await
                .map_err(|e| anyhow!("API request failed: {}", e))?;

            let item = gjson::get(&result, "@this.items.#(type=a)#.url_hints");

            let mut urls = Vec::new();
            item.each(|_, value| {
                let subdomain = value.get("subdomain").to_string();
                let slug = value.get("slug").to_string();
                urls.push(format!("https://{subdomain}.bandcamp.com/album/{slug}"));
                true
            });

            Ok(urls)
        })
    }

    fn fetch_album<'a>(&'a self, url: &'a str) -> BoxFuture<'a, Result<Album>> {
        Box::pin(async move { spider::fetch_album_result(url).await })
    }
}
