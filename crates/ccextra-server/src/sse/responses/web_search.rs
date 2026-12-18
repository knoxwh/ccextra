use serde_json::{Value, json};

/// web_search_call 的 query(对齐 codexWebSearchQuery:item/root 多路径)
pub(crate) fn web_search_query(root: &Value, item: &Value) -> String {
    for path in ["/action/query", "/query", "/input/query"] {
        if let Some(v) = item.pointer(path).and_then(|v| v.as_str())
            && !v.trim().is_empty()
        {
            return v.trim().to_string();
        }
        if let Some(v) = root.pointer(path).and_then(|v| v.as_str())
            && !v.trim().is_empty()
        {
            return v.trim().to_string();
        }
    }
    String::new()
}

/// web_search_call 的 results / action.sources / open_page → web_search_result 块数组
/// (对齐 CPA codexWebSearchResultContent + sub2api webSearchCallResults)
pub fn web_search_result_content(root: &Value, item: &Value) -> Vec<Value> {
    let candidates = [
        item.get("results"),
        root.get("results"),
        item.pointer("/action/sources"),
        root.pointer("/action/sources"),
    ];
    let mut out = Vec::new();
    if let Some(results) = candidates
        .into_iter()
        .flatten()
        .find_map(|v| v.as_array().filter(|arr| !arr.is_empty()))
    {
        for result in results {
            let url = result
                .get("url")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            if url.is_empty() {
                continue;
            }
            let mut title = result
                .get("title")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            if title.is_empty() {
                title.clone_from(&url);
            }
            out.push(json!({
                "type": "web_search_result",
                "title": title,
                "url": url,
                "page_age": null
            }));
        }
    }
    if out.is_empty()
        && let Some(action) = item.get("action").or_else(|| root.get("action"))
        && action.get("type").and_then(|v| v.as_str()) == Some("open_page")
        && let Some(url) = action
            .get("url")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        out.push(json!({
            "type": "web_search_result",
            "title": url,
            "url": url,
            "page_age": null
        }));
    }
    out
}
