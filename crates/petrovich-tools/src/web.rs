//! Чтение веб-страниц и поиск через Tavily. HTTPS обязателен, частные
//! адреса закрыты, редиректы отключены: адрес проверяется один раз и не
//! подменяется.

use std::net::IpAddr;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use petrovich_core::keys::is_key_rotation_status;
use petrovich_core::ApiKeys;
use url::Url;

use crate::html;

const DEFAULT_TAVILY_URL: &str = "https://api.tavily.com/search";

#[derive(Clone)]
pub struct Web {
    client: reqwest::Client,
    search_client: reqwest::Client,
    search_api_keys: ApiKeys,
    search_url: String,
    allow_private: bool,
    /// Клиент чтения ходит через прокси (например socks5h): DNS
    /// разрешает прокси, и локальная проверка адреса невозможна.
    fetch_via_proxy: bool,
    max_bytes: usize,
    max_chars: usize,
}

#[derive(Debug)]
pub struct Page {
    pub url: String,
    pub title: Option<String>,
    pub text: String,
}

impl Web {
    pub fn new(timeout_ms: u64, max_bytes: usize, allow_private: bool) -> Result<Self> {
        Self::with_search_proxy(timeout_ms, max_bytes, allow_private, "")
    }

    /// Клиент чтения через SOCKS/HTTP-прокси — для проверки обхода.
    pub fn with_fetch_proxy(
        timeout_ms: u64,
        max_bytes: usize,
        allow_private: bool,
        proxy: &str,
    ) -> Result<Self> {
        let mut web = Self::with_search_proxy(timeout_ms, max_bytes, allow_private, "")?;
        if !proxy.trim().is_empty() {
            web.fetch_via_proxy = true;
            web.client = reqwest::Client::builder()
                .timeout(Duration::from_millis(timeout_ms))
                .connect_timeout(Duration::from_secs(10))
                .redirect(reqwest::redirect::Policy::none())
                .user_agent(concat!("petrovich-assistant/", env!("CARGO_PKG_VERSION")))
                .proxy(reqwest::Proxy::all(proxy.trim())?)
                .build()
                .context("HTTP-клиент с прокси")?;
        }
        Ok(web)
    }

    /// Прокси для чтения страниц, сохраняя отдельный клиент поиска.
    pub fn with_fetch_client_proxy(mut self, timeout_ms: u64, proxy: &str) -> Result<Self> {
        if !proxy.trim().is_empty() {
            self.fetch_via_proxy = true;
            self.client = reqwest::Client::builder()
                .timeout(Duration::from_millis(timeout_ms))
                .connect_timeout(Duration::from_secs(10))
                .redirect(reqwest::redirect::Policy::none())
                .user_agent(concat!("petrovich-assistant/", env!("CARGO_PKG_VERSION")))
                .proxy(reqwest::Proxy::all(proxy.trim()).with_context(|| {
                    format!(
                        "web_fetch proxy {}",
                        petrovich_core::config::redact_proxy(proxy)
                    )
                })?)
                .build()
                .context("HTTP-клиент web_fetch")?;
        }
        Ok(self)
    }

    /// `search_proxy` применяется только к Tavily. Клиент чтения
    /// настраивается отдельно: без прокси — здесь, через
    /// `with_fetch_client_proxy` — общим прокси сети.
    pub fn with_search_proxy(
        timeout_ms: u64,
        max_bytes: usize,
        allow_private: bool,
        search_proxy: &str,
    ) -> Result<Self> {
        let build = |proxy: Option<&str>, public_only: bool| -> Result<reqwest::Client> {
            let mut b = reqwest::Client::builder()
                .timeout(Duration::from_millis(timeout_ms))
                .connect_timeout(Duration::from_secs(10))
                .redirect(reqwest::redirect::Policy::none())
                .user_agent(concat!("petrovich-assistant/", env!("CARGO_PKG_VERSION")));
            if let Some(proxy) = proxy {
                b = b.proxy(reqwest::Proxy::all(proxy).with_context(|| {
                    format!(
                        "search_proxy {}",
                        petrovich_core::config::redact_proxy(proxy)
                    )
                })?);
            }
            if public_only {
                b = b.dns_resolver(std::sync::Arc::new(PublicOnlyResolver));
            }
            b.build().context("HTTP-клиент web")
        };
        let client = build(None, !allow_private)?;
        let search_client = if search_proxy.trim().is_empty() {
            build(None, false)?
        } else {
            build(Some(search_proxy.trim()), false)?
        };
        Ok(Self {
            client,
            search_client,
            search_api_keys: ApiKeys::default(),
            search_url: DEFAULT_TAVILY_URL.to_owned(),
            allow_private,
            fetch_via_proxy: false,
            max_bytes,
            max_chars: 6000,
        })
    }

    pub async fn fetch(&self, raw: &str) -> Result<Page> {
        let url = self.validate(raw).await?;
        let resp = self
            .client
            .get(url.clone())
            .send()
            .await
            .with_context(|| format!("запрос {url}"))?;
        if !resp.status().is_success() {
            bail!("web: HTTP {} для {url}", resp.status());
        }
        let ctype = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        if !(ctype.starts_with("text/")
            || ctype.contains("json")
            || ctype.contains("xml")
            || ctype.is_empty())
        {
            bail!("web: неподдерживаемый тип {ctype}");
        }
        let bytes = crate::http_read(resp, self.max_bytes).await?;
        let body = String::from_utf8_lossy(&bytes);
        if ctype.contains("json") {
            return Ok(Page {
                url: url.to_string(),
                title: None,
                text: body.chars().take(self.max_chars).collect(),
            });
        }
        let (title, text) = html::extract(&body, self.max_chars);
        Ok(Page {
            url: url.to_string(),
            title,
            text,
        })
    }

    pub fn with_search_api(self, key: impl Into<String>) -> Self {
        self.with_search_api_keys(ApiKeys::single(key))
    }

    pub fn with_search_api_keys(mut self, keys: ApiKeys) -> Self {
        self.search_api_keys = keys;
        self
    }

    #[cfg(test)]
    fn with_search_url(mut self, url: impl Into<String>) -> Self {
        self.search_url = url.into();
        self
    }

    pub fn has_search_api(&self) -> bool {
        !self.search_api_keys.is_empty()
    }

    /// Поиск через Tavily с параметрами по умолчанию.
    pub async fn search(&self, query: &str) -> Result<Vec<SearchHit>> {
        self.search_with_options(query, 5, "basic").await
    }

    /// Поиск через Tavily с управляемой глубиной (`basic`/`advanced`) и числом результатов.
    pub async fn search_with_options(
        &self,
        query: &str,
        max_results: usize,
        depth: &str,
    ) -> Result<Vec<SearchHit>> {
        if !self.has_search_api() {
            bail!("веб-поиск не настроен: задайте Tavily API-ключ");
        }
        let max_results = max_results.clamp(1, 10);
        let depth = if depth.eq_ignore_ascii_case("advanced") {
            "advanced"
        } else {
            "basic"
        };
        self.search_tavily(query, max_results, depth).await
    }

    async fn search_tavily(
        &self,
        query: &str,
        max_results: usize,
        depth: &str,
    ) -> Result<Vec<SearchHit>> {
        let body = serde_json::json!({
            "query": query,
            "search_depth": depth,
            "max_results": max_results,
            "include_answer": true,
            "include_raw_content": false,
        });
        let mut attempt_keys = self.search_api_keys.attempt_iter();
        loop {
            let key = attempt_keys
                .next_key()
                .context("веб-поиск не настроен: задайте Tavily API-ключ")?;
            let resp = self
                .search_client
                .post(&self.search_url)
                .bearer_auth(key)
                .json(&body)
                .send()
                .await
                .context("Tavily: запрос")?;
            if resp.status().is_success() {
                let bytes = crate::http_read(resp, self.max_bytes).await?;
                return parse_tavily(&bytes, max_results);
            }
            let status = resp.status();
            let code = status.as_u16();
            if (is_key_rotation_status(code) || matches!(code, 432 | 433))
                && attempt_keys.has_untried()
            {
                tracing::warn!("Tavily: HTTP {status}; пробую следующий ключ");
                continue;
            }
            bail!("Tavily: HTTP {status}");
        }
    }

    async fn validate(&self, raw: &str) -> Result<Url> {
        let url = Url::parse(raw.trim()).context("web: неверный URL")?;
        if !url.username().is_empty() || url.password().is_some() {
            bail!("web: URL с учётными данными запрещён");
        }
        if !self.allow_private {
            check_scheme(&url)?;
        }
        let host = url.host_str().context("web: нет хоста")?.to_owned();
        if !self.allow_private {
            if is_private_name(&host) {
                bail!("web: частный адрес запрещён");
            }
            // IP-литерал проверяется без DNS в любом случае.
            if let Ok(ip) = host.parse::<IpAddr>() {
                if is_private_ip(ip) {
                    bail!("web: {host} — частный адрес");
                }
                return Ok(url);
            }
            if self.fetch_via_proxy {
                // Домен разрешает прокси (socks5h): локальный DNS здесь
                // ничего не доказывает — он может не знать заблокированный
                // домен или отдать другой адрес, чем прокси.
                return Ok(url);
            }
            let port = url.port_or_known_default().unwrap_or(443);
            let addrs: Vec<IpAddr> = tokio::net::lookup_host((host.as_str(), port))
                .await
                .with_context(|| format!("web: DNS {host}"))?
                .map(|a| a.ip())
                .collect();
            if addrs.is_empty() {
                bail!("web: {host} не разрешается");
            }
            if addrs.iter().any(|ip| is_private_ip(*ip)) {
                bail!("web: {host} указывает на частный адрес");
            }
        }
        Ok(url)
    }
}

#[derive(Debug, Clone)]
pub struct SearchHit {
    pub title: String,
    pub url: String,
    pub snippet: String,
}

fn parse_tavily(bytes: &[u8], max_results: usize) -> Result<Vec<SearchHit>> {
    let v: serde_json::Value = serde_json::from_slice(bytes).context("Tavily: не JSON")?;
    let mut out = Vec::new();
    if let Some(answer) = v
        .get("answer")
        .and_then(|a| a.as_str())
        .map(str::trim)
        .filter(|a| !a.is_empty())
    {
        out.push(SearchHit {
            title: "Краткая сводка".into(),
            url: String::new(),
            snippet: answer.chars().take(800).collect(),
        });
    }
    let arr = v
        .get("results")
        .and_then(|r| r.as_array())
        .context("Tavily: нет results")?;
    out.extend(
        arr.iter()
            .filter_map(|r| {
                Some(SearchHit {
                    title: r.get("title")?.as_str()?.to_owned(),
                    url: r.get("url")?.as_str()?.to_owned(),
                    snippet: r
                        .get("content")
                        .and_then(|c| c.as_str())
                        .unwrap_or("")
                        .chars()
                        .take(600)
                        .collect(),
                })
            })
            .take(max_results),
    );
    Ok(out)
}

fn check_scheme(url: &Url) -> Result<()> {
    if url.scheme() != "https" {
        bail!("web: разрешён только HTTPS (получено {})", url.scheme());
    }
    Ok(())
}

fn is_private_name(host: &str) -> bool {
    let h = host.trim_end_matches('.').to_ascii_lowercase();
    h == "localhost"
        || h.ends_with(".localhost")
        || h.ends_with(".local")
        || h.ends_with(".internal")
}

pub fn is_private_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_unspecified()
                || v4.is_documentation()
                || v4.is_multicast()
                // 0.0.0.0/8: «этот хост», в Linux ведёт на локальные сервисы.
                || a == 0
                // 100.64.0.0/10: CGNAT и адреса Tailscale.
                || (a == 100 && (64..128).contains(&b))
                // 198.18.0.0/15: стенды; 240.0.0.0/4: зарезервировано.
                || (a == 198 && (b == 18 || b == 19))
                || a >= 240
        }
        IpAddr::V6(v6) => {
            // ::ffff:192.168.1.1 — тот же частный IPv4 в записи IPv6.
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_private_ip(IpAddr::V4(v4));
            }
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_unique_local()
                || v6.is_unicast_link_local()
                || v6.is_multicast()
        }
    }
}

/// Разрешает имя и отказывает, если среди адресов есть частный. Этим же
/// ответом пользуется подключение, поэтому подменить адрес между проверкой
/// и запросом (DNS rebinding) нельзя.
struct PublicOnlyResolver;

impl reqwest::dns::Resolve for PublicOnlyResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_owned();
        Box::pin(async move {
            let addrs: Vec<std::net::SocketAddr> =
                tokio::net::lookup_host((host.as_str(), 0)).await?.collect();
            if addrs.is_empty() {
                return Err(format!("web: {host} не разрешается").into());
            }
            if addrs.iter().any(|a| is_private_ip(a.ip())) {
                return Err(format!("web: {host} указывает на частный адрес").into());
            }
            Ok(Box::new(addrs.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::serve_once;

    #[tokio::test]
    async fn fetches_and_extracts_page() {
        let (url, handle) = serve_once(
            200,
            "text/html",
            "<html><head><title>Т</title></head><body><p>Привет <b>мир</b></p></body></html>",
        )
        .await;
        let w = Web::new(5000, 100_000, true).unwrap();
        let page = w.fetch(&url).await.unwrap();
        assert_eq!(page.title.as_deref(), Some("Т"));
        assert_eq!(page.text, "Привет мир");
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn rejects_private_and_http_by_default() {
        let w = Web::new(5000, 100_000, false).unwrap();
        assert!(w.validate("http://example.com/").await.is_err());
        assert!(w.validate("https://127.0.0.1/").await.is_err());
        assert!(w.validate("https://localhost/").await.is_err());
        assert!(w.validate("https://user:pass@example.com/").await.is_err());
    }

    #[test]
    fn parses_tavily_results() {
        let body = r#"{"results":[{"title":"A","url":"https://a","content":"one"},{"title":"B","url":"https://b","content":"two"}]}"#;
        let hits = parse_tavily(body.as_bytes(), 5).unwrap();
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].title, "A");
        assert_eq!(hits[0].url, "https://a");
        assert_eq!(hits[0].snippet, "one");
    }

    #[tokio::test]
    async fn search_requires_tavily_key() {
        let w = Web::new(5000, 100_000, true).unwrap();
        assert!(w.search("погода").await.is_err());
    }

    #[tokio::test]
    async fn search_rotates_tavily_keys_on_rate_and_plan_limits() {
        let ok_body = r#"{"results":[{"title":"A","url":"https://a","content":"ok"}]}"#;
        let (url, handle) = crate::testutil::serve_sequence_auth(vec![
            (429, "application/json", r#"{"error":"rate limit"}"#),
            (432, "application/json", r#"{"error":"plan limit"}"#),
            (200, "application/json", ok_body),
        ])
        .await;
        let w = Web::new(5000, 100_000, true)
            .unwrap()
            .with_search_url(url)
            .with_search_api_keys(ApiKeys::from_values(["t1", "t2", "t3"]));
        let hits = w.search("погода").await.unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].title, "A");
        let auths = handle.await.unwrap();
        assert_eq!(
            auths,
            vec![
                Some("Bearer t1".into()),
                Some("Bearer t2".into()),
                Some("Bearer t3".into()),
            ]
        );
    }

    #[test]
    fn private_ip_classes() {
        for ip in [
            "127.0.0.1",
            "10.1.2.3",
            "192.168.1.1",
            "169.254.1.1",
            "::1",
            "fd00::1",
            "::ffff:192.168.1.1",
            "::ffff:127.0.0.1",
            "100.100.1.2",
            "0.1.2.3",
            "224.0.0.1",
            "ff02::1",
        ] {
            assert!(is_private_ip(ip.parse().unwrap()), "{ip}");
        }
        for ip in [
            "1.1.1.1",
            "8.8.8.8",
            "100.128.0.1",
            "2606:4700::1111",
            "::ffff:8.8.8.8",
        ] {
            assert!(!is_private_ip(ip.parse().unwrap()), "{ip}");
        }
    }

    #[tokio::test]
    async fn resolver_refuses_private_answers() {
        use reqwest::dns::Resolve;
        let name: reqwest::dns::Name = "localhost".parse().unwrap();
        assert!(PublicOnlyResolver.resolve(name).await.is_err());
    }
}
