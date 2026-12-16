//! Search backends: Brave Search API and Kagi Search API.

use dom_smoothie::dom_query::Document;
use serde::Deserialize;
use serde_json::Value as JsonValue;

use crate::UNTRUSTED_NOTE;
use crate::credentials::SearchBackend;
use crate::http::describe_error;

const BRAVE_ENDPOINT: &str = "https://api.search.brave.com/res/v1/web/search";
const KAGI_ENDPOINT: &str = "https://kagi.com/api/v0/search";
pub(crate) const DEFAULT_RESULTS: usize = 8;
pub(crate) const MAX_RESULTS: usize = 20;
const MAX_ERROR_CHARS: usize = 500;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Recency {
    Day,
    Week,
    Month,
    Year,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SearchQuery {
    pub(crate) query: String,
    pub(crate) site: Option<String>,
    pub(crate) recency: Option<Recency>,
    pub(crate) max_results: usize,
}

impl SearchQuery {
    fn effective_query(&self) -> String {
        match self
            .site
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(site) => format!("{} site:{site}", self.query.trim()),
            None => self.query.trim().to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SearchResult {
    pub(crate) title: String,
    pub(crate) url: String,
    pub(crate) snippet: String,
    pub(crate) date: Option<String>,
}

pub(crate) async fn search(
    client: &reqwest::Client,
    backend: SearchBackend,
    api_key: &str,
    query: &SearchQuery,
) -> Result<Vec<SearchResult>, String> {
    let request = match backend {
        SearchBackend::Brave => {
            let mut params = vec![
                ("q", query.effective_query()),
                ("count", query.max_results.clamp(1, MAX_RESULTS).to_string()),
            ];
            if let Some(recency) = query.recency {
                let freshness = match recency {
                    Recency::Day => "pd",
                    Recency::Week => "pw",
                    Recency::Month => "pm",
                    Recency::Year => "py",
                };
                params.push(("freshness", freshness.to_string()));
            }
            client
                .get(BRAVE_ENDPOINT)
                .query(&params)
                .header(reqwest::header::ACCEPT, "application/json")
                .header("X-Subscription-Token", api_key)
        }
        // The Kagi search API has no recency filter; it is ignored.
        SearchBackend::Kagi => client
            .get(KAGI_ENDPOINT)
            .query(&[
                ("q", query.effective_query()),
                ("limit", query.max_results.clamp(1, MAX_RESULTS).to_string()),
            ])
            .header(reqwest::header::AUTHORIZATION, format!("Bot {api_key}")),
    };
    let response = request.send().await.map_err(describe_error)?;
    let status = response.status();
    let body = response.text().await.map_err(describe_error)?;
    if !status.is_success() {
        return Err(api_error(backend, status, &body));
    }
    let json: JsonValue = serde_json::from_str(&body).map_err(|err| {
        format!(
            "{} returned an unexpected response: {err}",
            backend.display_name()
        )
    })?;
    let mut results = match backend {
        SearchBackend::Brave => parse_brave(&json),
        SearchBackend::Kagi => parse_kagi(&json)?,
    };
    results.truncate(query.max_results.clamp(1, MAX_RESULTS));
    Ok(results)
}

/// Runs a small query to check that `api_key` is accepted.
pub async fn verify_api_key(backend: SearchBackend, api_key: &str) -> Result<(), String> {
    let client = crate::http::api_client()?;
    let query = SearchQuery {
        query: "rust programming language".to_string(),
        site: None,
        recency: None,
        max_results: 1,
    };
    search(&client, backend, api_key, &query).await.map(|_| ())
}

fn api_error(backend: SearchBackend, status: reqwest::StatusCode, body: &str) -> String {
    const REJECTED: &str = " The API key was rejected; it can be replaced with /websearch or `cortecs-codex login --web-search`.";
    let hint = match status.as_u16() {
        401 | 403 => REJECTED,
        422 if body.contains("SUBSCRIPTION_TOKEN_INVALID") => REJECTED,
        402 => " The account has no search credit left.",
        429 => " Rate limit reached; wait a moment before searching again.",
        _ => "",
    };
    let detail: String = body.trim().chars().take(MAX_ERROR_CHARS).collect();
    format!(
        "{} returned HTTP {status}.{hint}{}",
        backend.display_name(),
        if detail.is_empty() {
            String::new()
        } else {
            format!(" Response: {detail}")
        }
    )
}

fn str_field(value: &JsonValue, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(JsonValue::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Snippets contain `<strong>` highlighting and HTML entities.
fn plain_text(snippet: &str) -> String {
    if !snippet.contains(['<', '&']) {
        return snippet.split_whitespace().collect::<Vec<_>>().join(" ");
    }
    Document::from(format!("<p>{snippet}</p>").as_str())
        .select("p")
        .text()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn parse_brave(json: &JsonValue) -> Vec<SearchResult> {
    json.pointer("/web/results")
        .and_then(JsonValue::as_array)
        .into_iter()
        .flatten()
        .filter_map(|item| {
            let url = str_field(item, "url")?;
            let mut snippet = plain_text(&str_field(item, "description").unwrap_or_default());
            if let Some(extra) = item.get("extra_snippets").and_then(JsonValue::as_array) {
                for extra in extra.iter().filter_map(JsonValue::as_str).take(2) {
                    snippet.push_str(" … ");
                    snippet.push_str(&plain_text(extra));
                }
            }
            Some(SearchResult {
                title: plain_text(&str_field(item, "title").unwrap_or_else(|| url.clone())),
                url,
                snippet,
                date: str_field(item, "age").or_else(|| str_field(item, "page_age")),
            })
        })
        .collect()
}

fn parse_kagi(json: &JsonValue) -> Result<Vec<SearchResult>, String> {
    if let Some(errors) = json.get("error").and_then(JsonValue::as_array)
        && !errors.is_empty()
    {
        let messages = errors
            .iter()
            .filter_map(|error| str_field(error, "msg"))
            .collect::<Vec<_>>()
            .join("; ");
        return Err(format!("Kagi returned an error: {messages}"));
    }
    Ok(json
        .get("data")
        .and_then(JsonValue::as_array)
        .into_iter()
        .flatten()
        // t = 0: search result; t = 1: related searches.
        .filter(|item| item.get("t").and_then(JsonValue::as_i64) == Some(0))
        .filter_map(|item| {
            let url = str_field(item, "url")?;
            Some(SearchResult {
                title: plain_text(&str_field(item, "title").unwrap_or_else(|| url.clone())),
                url,
                snippet: plain_text(&str_field(item, "snippet").unwrap_or_default()),
                date: str_field(item, "published")
                    .map(|date| date.split('T').next().unwrap_or(&date).to_string()),
            })
        })
        .collect())
}

pub(crate) fn format_results(
    backend: SearchBackend,
    query: &SearchQuery,
    results: &[SearchResult],
) -> String {
    let mut out = format!(
        "Search results for \"{}\" ({}):\n",
        query.effective_query(),
        backend.display_name()
    );
    if results.is_empty() {
        out.push_str("\nNo results. Try different or fewer search terms.\n");
        return out;
    }
    out.push_str(UNTRUSTED_NOTE);
    out.push('\n');
    for (index, result) in results.iter().enumerate() {
        out.push_str(&format!(
            "\n{}. {}\n   {}\n",
            index + 1,
            result.title,
            result.url
        ));
        let snippet = match (&result.date, result.snippet.is_empty()) {
            (Some(date), false) => format!("{date} · {}", result.snippet),
            (Some(date), true) => date.clone(),
            (None, false) => result.snippet.clone(),
            (None, true) => continue,
        };
        out.push_str(&format!("   {snippet}\n"));
    }
    out.push_str("\nUse web_fetch to read a result.");
    out
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;
    use serde_json::json;

    use super::*;

    fn query() -> SearchQuery {
        SearchQuery {
            query: "rust async".into(),
            site: Some("docs.rs".into()),
            recency: None,
            max_results: 5,
        }
    }

    #[test]
    fn parses_brave_results() {
        let json = json!({"web": {"results": [
            {"title": "Async &amp; Rust", "url": "https://a.example/",
             "description": "The <strong>async</strong> book", "age": "2 days ago",
             "extra_snippets": ["More &lt;text&gt;"]},
            {"title": "no url"}
        ]}});
        assert_eq!(
            parse_brave(&json),
            vec![SearchResult {
                title: "Async & Rust".into(),
                url: "https://a.example/".into(),
                snippet: "The async book … More <text>".into(),
                date: Some("2 days ago".into()),
            }]
        );
    }

    #[test]
    fn parses_kagi_results_and_errors() {
        let json = json!({"data": [
            {"t": 0, "url": "https://k.example/", "title": "Kagi", "snippet": "Hi",
             "published": "2026-01-02T03:04:05Z"},
            {"t": 1, "list": ["related"]}
        ]});
        assert_eq!(
            parse_kagi(&json).unwrap(),
            vec![SearchResult {
                title: "Kagi".into(),
                url: "https://k.example/".into(),
                snippet: "Hi".into(),
                date: Some("2026-01-02".into()),
            }]
        );
        let error = json!({"error": [{"code": 1, "msg": "Unauthorized"}], "data": null});
        assert_eq!(
            parse_kagi(&error).unwrap_err(),
            "Kagi returned an error: Unauthorized"
        );
    }

    #[test]
    fn formats_results() {
        let results = vec![
            SearchResult {
                title: "One".into(),
                url: "https://one.example/".into(),
                snippet: "First".into(),
                date: Some("2026-01-01".into()),
            },
            SearchResult {
                title: "Two".into(),
                url: "https://two.example/".into(),
                snippet: String::new(),
                date: None,
            },
        ];
        assert_eq!(
            format_results(SearchBackend::Brave, &query(), &results),
            format!(
                "Search results for \"rust async site:docs.rs\" (Brave Search):\n\
             {UNTRUSTED_NOTE}\n\
             \n1. One\n   https://one.example/\n   2026-01-01 · First\n\
             \n2. Two\n   https://two.example/\n\
             \nUse web_fetch to read a result."
            )
        );
    }

    #[test]
    fn explains_rejected_keys() {
        let message = api_error(
            SearchBackend::Brave,
            reqwest::StatusCode::UNAUTHORIZED,
            "{\"error\":\"bad token\"}",
        );
        assert!(
            message.starts_with(
                "Brave Search returned HTTP 401 Unauthorized. The API key was rejected"
            )
        );
    }
}
