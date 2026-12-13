use serde_json::{Value, json};

use super::SearchArgs;

const MAX_BYTES: usize = 24_000;
pub(super) const SEARCH_RESULT_CAP: usize = 50;

pub(super) fn render(mut response: Value, args: &SearchArgs, mut query: Value) -> Value {
    if args.limit.is_some_and(|limit| limit > SEARCH_RESULT_CAP) {
        crate::service::agent_v1::warnings::push(
            &mut response,
            json!({
                "code":"LIMIT_CAPPED", "message":format!("limit capped at {SEARCH_RESULT_CAP}"),
            }),
        );
    }
    let generation = response
        .as_object_mut()
        .and_then(|object| object.remove("_search_generation"));
    let diagnostics = args.diagnostics.unwrap_or(false);
    let compact = args.compact.unwrap_or(true);
    if !diagnostics {
        let material_warning = response["warnings"].as_array().is_some_and(|warnings| {
            warnings.iter().any(|w| {
                !matches!(
                    w["code"].as_str(),
                    Some("INDEX_FILES_SKIPPED" | "NO_EXACT_MATCH")
                )
            })
        });
        if let Some(meta) = response["_meta"].as_object_mut() {
            meta.retain(|key, value| {
                key == "confidence" && (material_warning || value != "partial")
            });
        }
        if let Some(warnings) = response["warnings"].as_array_mut() {
            for warning in warnings {
                *warning = json!({"code":warning["code"]});
            }
        }
    }
    if response["ok"] != true {
        return response;
    }
    let mut hits = response["data"]["items"]
        .as_array_mut()
        .map(std::mem::take)
        .unwrap_or_default();
    if !hits.is_empty()
        && let Some(data) = response["data"].as_object_mut()
    {
        data.remove("suggestions");
    }
    if hits.iter().any(|hit| hit["snippet_truncated"] == true) {
        response["_meta"]["confidence"] = json!("partial");
        crate::service::agent_v1::warnings::push(&mut response, json!({"code":"LINE_TRUNCATED"}));
    }
    let budget = args.max_tokens.map_or(MAX_BYTES, |cap| {
        (cap as usize).saturating_mul(4).clamp(64, MAX_BYTES)
    });
    if hits.len() == 1
        && hits[0].to_string().len() + 256 > budget
        && hits[0]
            .as_object_mut()
            .and_then(|row| row.remove("body"))
            .is_some()
        && let Some(warnings) = response["warnings"].as_array_mut()
    {
        warnings.push(json!({"code":"BODY_OMITTED"}));
    }
    if hits.is_empty()
        && response["data"]["truncated"] != true
        && args.mode.as_deref() == Some("regex")
        && args.query.split_whitespace().count() > 2
    {
        response["data"]["hint"] = json!("Try a short source pattern or mode=nl for a question.");
    }
    if hits.is_empty()
        && args.cursor.is_none()
        && response["data"]["truncated"] != true
        && compact
        && !diagnostics
        && response.get("index").is_none()
        && response["warnings"].as_array().is_none_or(|warnings| {
            warnings
                .iter()
                .all(|warning| warning["code"] == "NO_MATCH" || warning["code"] == "NO_EXACT_MATCH")
        })
    {
        let mut miss = json!({"ok":true,"data":{"status":"NO_MATCH"}});
        for key in ["hint", "suggestions"] {
            if let Some(value) = response["data"].get(key) {
                miss["data"][key] = value.clone();
            }
        }
        return miss;
    }
    let fallback_limit = if args.score_gap == Some(false) { 8 } else { 25 };
    let cap = args
        .limit
        .unwrap_or(fallback_limit)
        .clamp(1, SEARCH_RESULT_CAP);
    let end = if args.score_gap.unwrap_or(true) && args.mode.as_deref() != Some("regex") {
        score_cutoff(&hits)
    } else {
        hits.len()
    };
    query.as_object_mut().unwrap().remove("cursor");
    let binding = generation
        .filter(|stamp| stamp.is_array() && end > 1)
        .map(|stamp| {
            let payload = json!([query, stamp, hits]);
            blake3::hash(payload.to_string().as_bytes()).to_hex()[..24].to_owned()
        });
    let offset = match args.cursor.as_deref() {
        None => 0,
        Some(cursor) => {
            let valid = cursor.split_once('.').and_then(|(token, offset)| {
                (Some(token) == binding.as_deref()).then_some(())?;
                offset
                    .parse::<usize>()
                    .ok()
                    .filter(|offset| *offset > 0 && *offset < end)
            });
            let Some(offset) = valid else {
                return json!({"ok":false,"error":{"code":"STALE_SEARCH_CURSOR"}});
            };
            offset
        }
    };
    let next = (offset + cap).min(end);
    let neighbors = response["data"]
        .as_object_mut()
        .and_then(|object| object.remove("neighbors"));
    for cursor in (offset..=next).rev() {
        let mut page = response.clone();
        if compact {
            page["data"] = compact_rows(&hits[offset..cursor]);
            for key in ["scan", "truncated", "suggestions", "more_paths", "hint"] {
                if let Some(value) = response["data"].get(key) {
                    page["data"][key] = value.clone();
                }
            }
        } else {
            page["data"]["items"] = json!(&hits[offset..cursor]);
        }
        if cursor < end {
            page["data"]["truncated"] = json!(true);
            if cursor > offset
                && let Some(binding) = binding.as_deref()
            {
                page["data"]["cursor"] = json!(format!("{binding}.{cursor}"));
            }
        }
        if cursor > offset
            && offset == 0
            && let Some(neighbors) = neighbors.as_ref()
        {
            page["data"]["neighbors"] = neighbors.clone();
            if page.to_string().len() > budget {
                page["data"].as_object_mut().unwrap().remove("neighbors");
            }
        }
        if page.to_string().len() <= budget {
            return page;
        }
    }
    let scan = response["data"].get("scan").cloned();
    if scan.is_some()
        || response.get("index").is_some()
        || args.limit.is_some_and(|limit| limit > SEARCH_RESULT_CAP)
    {
        response["data"] = json!({"truncated":true});
        if let Some(scan) = scan {
            response["data"]["scan"] = scan;
        }
        return response;
    }
    json!({"ok":true,"data":{"truncated":true}})
}

fn score_cutoff(hits: &[Value]) -> usize {
    hits.windows(2)
        .enumerate()
        .skip(4)
        .find_map(|(i, pair)| {
            let high = pair[0]["score"].as_f64()?;
            let low = pair[1]["score"].as_f64()?;
            (high > 0.0 && low < 0.65 * high).then_some(i + 1)
        })
        .unwrap_or(hits.len())
}

fn compact_rows(hits: &[Value]) -> Value {
    let mut files = Vec::new();
    let mut rows = Vec::new();
    for hit in hits {
        let reference = &hit["ref"];
        let path = reference["path"].as_str().unwrap_or_default();
        let index = files
            .iter()
            .position(|file| *file == path)
            .unwrap_or_else(|| {
                files.push(path);
                files.len() - 1
            });
        let id = hit["symbol"]
            .as_str()
            .or_else(|| reference["id"].as_str())
            .or_else(|| reference["stable_id"].as_str());
        let kind = id
            .and_then(|id| id.rsplit_once('#'))
            .map_or("line", |(_, kind)| kind);
        let name = reference["title"].as_str().unwrap_or_default();
        let mut row = vec![
            json!(index),
            hit["line"].clone(),
            json!(kind),
            json!(name),
            hit["snippet"].clone(),
            json!(id),
        ];
        let mut flags = Vec::new();
        if hit["match_type"] == "fuzzy" {
            flags.push("FUZZY");
        }
        if hit["source_drift"] == true {
            flags.push("SOURCE_DRIFT");
        }
        if hit.get("body").is_some() || !flags.is_empty() {
            row.push(hit["body"].clone());
        }
        if !flags.is_empty() {
            row.push(json!(flags));
        }
        rows.push(row);
    }
    json!({"files":files,"rows":rows})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn score_gap_can_be_ablated() {
        let query = json!({"query": "two words"});
        let items: Vec<_> = [0.8, 0.79, 0.78, 0.76, 0.73, 0.4, 0.39]
            .into_iter()
            .map(|score| json!({"score":score}))
            .collect();
        let response = json!({"ok":true,"data":{"items": items}});
        let args = serde_json::from_value(query.clone()).unwrap();
        assert_eq!(
            render(response.clone(), &args, query.clone())["data"]["rows"]
                .as_array()
                .unwrap()
                .len(),
            5
        );
        let off = json!({"query":"two words","score_gap":false});
        let args = serde_json::from_value(off.clone()).unwrap();
        assert_eq!(
            render(response, &args, off)["data"]["rows"]
                .as_array()
                .unwrap()
                .len(),
            7
        );
    }
}
