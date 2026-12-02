//! Small, ordered reference packets. Only the paper text participates in routing.
use serde_json::{json, Value};

const GUIDES: [(&str, &str, &[&str]); 3] = [
    (
        "layout",
        include_str!("../../resources/cloud-direct/listening/layout.md"),
        &[
            "complete",
            "fill in",
            "notes",
            "table",
            "form below",
            "flow chart",
            "flow-chart",
            "flowchart",
            "summary",
            "sentence",
        ],
    ),
    (
        "choices",
        include_str!("../../resources/cloud-direct/listening/choices.md"),
        &[
            "choose",
            "letter",
            "match",
            "classification",
            "option",
            "list of words",
            "which two",
            "which three",
        ],
    ),
    (
        "visual",
        include_str!("../../resources/cloud-direct/listening/visual.md"),
        &[
            "map",
            "diagram",
            "plan below",
            "label the plan",
            "floor plan",
            "illustration",
            "picture",
        ],
    ),
];

pub(super) fn selected(input: &Value) -> Vec<&'static str> {
    let question_text = input["pageTexts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| p["text"].as_str())
        .filter(|t| !t.starts_with("SUPPLEMENTARY ANSWER KEY"))
        .flat_map(str::split_whitespace)
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();
    GUIDES
        .iter()
        .filter(|(_, _, cues)| cues.iter().any(|cue| question_text.contains(cue)))
        .map(|(name, _, _)| *name)
        .collect()
}

pub(crate) fn packet(names: &Value) -> String {
    GUIDES
        .iter()
        .filter(|(name, _, _)| {
            names
                .as_array()
                .is_some_and(|a| a.iter().any(|v| v.as_str() == Some(name)))
        })
        .map(|(_, guide, _)| guide.trim())
        .collect::<Vec<_>>()
        .join("\n\n")
}

pub(super) fn all() -> Value {
    json!(GUIDES.map(|(name, _, _)| name))
}

pub(crate) fn requested(reply: &Value, loaded: &Value) -> Option<Value> {
    let names = reply.as_object()?.get("requestGuides")?.as_array()?;
    let missing: Vec<_> = GUIDES
        .iter()
        .map(|(name, _, _)| *name)
        .filter(|name| {
            names.iter().any(|v| v.as_str() == Some(name))
                && !loaded
                    .as_array()
                    .is_some_and(|a| a.iter().any(|v| v.as_str() == Some(name)))
        })
        .collect();
    (!missing.is_empty()).then(|| json!(missing))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routing_uses_question_evidence_and_lookup_only_returns_missing_guides() {
        let input = json!({"pageTexts":[{"text":"Questions 1–4 Complete the table."},
            {"text":"SUPPLEMENTARY ANSWER KEY — map and matching"}]});
        assert_eq!(selected(&input), vec!["layout"]);
        let loaded = json!(["layout"]);
        assert_eq!(
            requested(
                &json!({"requestGuides":["visual","layout","visual","choices"]}),
                &loaded
            ),
            Some(json!(["choices", "visual"]))
        );
        assert_eq!(
            requested(&json!({"requestGuides":["layout","unknown"]}), &loaded),
            None
        );
        assert!(selected(&json!({"pageTexts":[],"pages":[{"pageIndex":1}]})).is_empty());
    }
}
