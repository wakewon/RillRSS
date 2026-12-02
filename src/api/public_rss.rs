//! Read-only RSS 2.0 export of one subscription's published articles.

use anyhow::Result;
use askama::Template;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use rusqlite::{Connection, OptionalExtension, params};

use crate::app::AppRef;
use crate::feeds::parse::{Enclosure, Media};
use crate::util::{html, urlnorm};

pub const ITEM_LIMIT: i64 = 50;

pub fn feed_url(base: &str, token: &str) -> String {
    format!("{base}/rss/{token}/feed.xml")
}

#[derive(Template)]
#[template(path = "public_feed.xml")]
struct Feed {
    title: String,
    link: String,
    description: String,
    self_url: String,
    items: Vec<Item>,
}

struct Item {
    guid: String,
    title: String,
    link: Option<String>,
    author: Option<String>,
    date: Option<String>,
    content: String,
    enclosure: Option<Enclosure>,
}

fn render_feed(conn: &mut Connection, token: &str, base: &str) -> Result<Option<String>> {
    // Resolve the token and read its articles from the same SQLite snapshot.
    let tx = conn.transaction()?;
    let channel = tx
        .query_row(
            "SELECT id, COALESCE(NULLIF(NULLIF(title, url), ''), 'RillRSS'), NULLIF(site_url, url), description
         FROM feeds WHERE public_rss_token = ?",
            [token],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, Option<String>>(3)?,
                ))
            },
        )
        .optional()?;
    let Some((feed_id, title, site, description)) = channel else {
        return Ok(None);
    };

    let image_base = html::escape(base);
    let items = tx
        .prepare(
            "SELECT id, story_id, title, link, author, published_at, content, media FROM items
         WHERE feed_id = ? AND hidden = 0 AND superseded_by IS NULL
         ORDER BY published_at DESC, id DESC LIMIT ?",
        )?
        .query_map(params![feed_id, ITEM_LIMIT], |r| {
            let id: i64 = r.get(0)?;
            let story_id: Option<i64> = r.get(1)?;
            let link: Option<String> = r.get(3)?;
            let media: Option<String> = r.get(7)?;
            let enclosure = Media::from_json(media.as_deref()).enclosures.into_iter().find_map(|mut e| {
                e.url = urlnorm::resolve(None, &e.url)?;
                if e.mime.is_empty() {
                    e.mime = "application/octet-stream".into();
                }
                Some(e)
            });
            Ok(Item {
                // Reprocessing creates a new item row for the same story.
                guid: match story_id {
                    Some(story) => format!("{base}/#story-{story}"),
                    None => format!("{base}/#item-{id}"),
                },
                title: r.get(2)?,
                link: link.and_then(|s| urlnorm::resolve(None, &s)),
                author: r.get(4)?,
                date: chrono::DateTime::from_timestamp(r.get(5)?, 0).map(|d| d.format("%a, %d %b %Y %H:%M:%S GMT").to_string()),
                content: html::expand_base(r.get_ref(6)?.as_str()?, &image_base),
                enclosure,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    tx.commit()?;

    let mut xml = Feed {
        description: description.filter(|s| !s.trim().is_empty()).unwrap_or_else(|| title.clone()),
        title,
        link: site.and_then(|s| urlnorm::resolve(None, &s)).unwrap_or_else(|| base.to_owned()),
        self_url: feed_url(base, token),
        items,
    }
    .render()?;
    // XML 1.0 forbids these code points even as character references. Upstream
    // metadata or translated HTML containing one must not break the entire feed.
    xml.retain(|c| matches!(c, '\t' | '\n' | '\r') || (c >= ' ' && c != '\u{fffe}' && c != '\u{ffff}'));
    Ok(Some(xml))
}

pub async fn get(State(app): State<AppRef>, Path(token): Path<String>, headers: HeaderMap) -> Response {
    let base = super::request_base(&app, &headers).await;
    let result = app.db.call(move |conn| render_feed(conn, &token, &base)).await;
    let xml = match result {
        Ok(Some(xml)) => xml,
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(e) => {
            tracing::error!("rendering public RSS: {e:#}");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let tag = format!("\"{}\"", blake3::hash(xml.as_bytes()).to_hex());
    let unchanged = headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|s| s.split(','))
        .map(str::trim)
        .any(|s| s == "*" || s.strip_prefix("W/").unwrap_or(s) == tag);
    let mut response = if unchanged {
        StatusCode::NOT_MODIFIED.into_response()
    } else {
        ([(header::CONTENT_TYPE, "application/rss+xml; charset=utf-8")], xml).into_response()
    };
    let h = response.headers_mut();
    h.insert(header::ETAG, HeaderValue::from_str(&format!("W/{tag}")).expect("quoted hex digest"));
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("private, no-cache"));
    h.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("*"));
    h.insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    h.insert("x-robots-tag", HeaderValue::from_static("noindex, nofollow"));
    h.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    response
}
