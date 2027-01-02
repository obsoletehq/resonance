use serde_json::{Value, json};

use super::transport::{Live, Transport};
use crate::{
    innertube::{
        Result,
        json::{find_object, items, object, record, str_of, walk_records},
        mappers::{shelf::map_shelf, text::get_text},
        profiles::WEB_REMIX,
    },
    models::Shelf,
};

const HOME_CONTINUATIONS: usize = 3;

fn section_list(body: &Value) -> Option<&Value> {
    record(body, &["continuationContents", "sectionListContinuation"])
        .or_else(|| find_object(body, "sectionListRenderer"))
}

fn page(body: &Value) -> (Vec<Shelf>, Option<String>) {
    let Some(list) = section_list(body) else {
        return (Vec::new(), None);
    };
    let shelves = items(list, "contents")
        .iter()
        .filter_map(map_shelf)
        .collect();
    let next = items(list, "continuations")
        .iter()
        .find_map(|entry| str_of(object(entry, "nextContinuationData")?, "continuation"))
        .map(str::to_owned);
    (shelves, next)
}

pub async fn home_with(transport: &impl Transport) -> Result<Vec<Shelf>> {
    let body = transport
        .post("browse", json!({ "browseId": "FEmusic_home" }))
        .await?;
    let (mut shelves, mut next) = page(&body);
    for _ in 0..HOME_CONTINUATIONS {
        let Some(token) = next else {
            break;
        };
        let query = format!("&ctoken={token}&continuation={token}");
        let answer = transport
            .send(
                &WEB_REMIX,
                "browse",
                json!({ "continuation": token }),
                &query,
            )
            .await;
        let Ok(body) = answer else {
            break;
        };
        let (more, after) = page(&body);
        shelves.extend(more);
        next = after.filter(|after| *after != token);
    }
    Ok(shelves)
}

pub async fn home() -> Result<Vec<Shelf>> {
    home_with(&Live).await
}

pub async fn charts_with(transport: &impl Transport) -> Result<Vec<Shelf>> {
    let body = transport
        .post("browse", json!({ "browseId": "FEmusic_charts" }))
        .await?;
    Ok(page(&body).0)
}

pub async fn charts() -> Result<Vec<Shelf>> {
    charts_with(&Live).await
}

fn suggestion_texts(body: &Value) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    walk_records(body, &mut |entry| {
        let suggestion = object(entry, "searchSuggestionRenderer")
            .or_else(|| object(entry, "historySuggestionRenderer"));
        let Some(suggestion) = suggestion else {
            return false;
        };
        if let Some(text) = get_text(suggestion.get("suggestion"))
            && !found.contains(&text)
        {
            found.push(text);
        }
        true
    });
    found
}

pub async fn suggestions(query: &str) -> Result<Vec<String>> {
    if query.trim().is_empty() {
        return Ok(Vec::new());
    }
    let body = Live
        .post("music/get_search_suggestions", json!({ "input": query }))
        .await?;
    Ok(suggestion_texts(&body))
}
