//! Bind model-supplied page coordinates to question-paper pixels owned by this job.
use super::{page_needs_visual_evidence, pdf_page_text_layers, select_question_image_pages};
use crate::{job_store::load_job, util::job_dir, CommandResult};
use serde_json::{json, Value};
use std::path::Path;

fn normalized_crop(value: &Value) -> Option<[f64; 4]> {
    let [x, y, w, h]: [f64; 4] = serde_json::from_value(value.clone()).ok()?;
    (x >= 0. && y >= 0. && w > 0. && h > 0. && x + w <= 1. && y + h <= 1.).then_some([x, y, w, h])
}

fn legacy_page(texts: &[(usize, String)], start: Option<u64>, sole_group: bool) -> Option<u64> {
    let mut matching = texts.iter().filter(|(_, text)| {
        text.lines().any(|line| {
            let mut words = line
                .split(|c: char| !c.is_ascii_alphanumeric())
                .filter(|s| !s.is_empty());
            matches!(
                words.next().map(str::to_ascii_lowercase).as_deref(),
                Some("questions" | "question")
            ) && start.is_some()
                && words.next().and_then(|s| s.parse().ok()) == start
        })
    });
    if let Some((page, _)) = matching.next() {
        return matching.next().is_none().then_some(*page as u64);
    }
    if !sole_group {
        return None;
    }
    let mut visual = texts.iter().filter(|(_, t)| page_needs_visual_evidence(t));
    let first = visual.next()?.0;
    visual.next().is_none().then_some(first as u64)
}

pub(super) fn attach(
    root: &Path,
    job_id: &str,
    raw: &Value,
    doc: &mut Value,
    sent: Option<&Value>,
) -> CommandResult<()> {
    let groups: Vec<_> = doc["taskGroups"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
        .filter(|(i, g)| {
            matches!(
                g["taskType"].as_str(),
                Some("plan_map_label_completion" | "diagram_label_completion")
            ) || raw["taskGroups"][*i]["sourceVisual"].is_object()
        })
        .map(|(i, _)| i)
        .collect();
    if groups.is_empty() {
        return Ok(());
    }
    let job = load_job(root, job_id)?;
    let (source, path) = crate::auto_pipeline::main_source_for_cloud(root, &job)?;
    let texts = pdf_page_text_layers(&path);
    let extracted;
    let pages = match sent {
        Some(sent) => sent,
        None => {
            extracted = select_question_image_pages(
                &crate::auto_pipeline::main_question_pdf_images(root, &job, true)?.0,
                &texts,
                true,
            );
            &extracted
        }
    };
    let dir = job_dir(root, job_id);
    let real_dir = dir.canonicalize().map_err(|e| e.to_string())?;
    let sole_group = groups.len() == 1;
    for index in groups {
        let hint = &raw["taskGroups"][index]["sourceVisual"];
        let group = &doc["taskGroups"][index];
        let task_id = group["taskId"].as_str().unwrap_or("group").to_string();
        let page = if hint.is_null() {
            legacy_page(&texts, group["displayRange"]["start"].as_u64(), sole_group)
        } else {
            hint["page"].as_u64().filter(|n| *n > 0)
        };
        let image = pages["pages"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|p| page.is_some() && p["pageIndex"].as_u64() == page)
            .and_then(|p| p["images"].as_array())
            .and_then(|images| {
                if let Some(number) = hint.get("embeddedImage") {
                    let index = usize::try_from(number.as_u64()?.checked_sub(1)?).ok()?;
                    images.get(index).filter(|i| i["renderedFallback"] != true)
                } else {
                    images.iter().find(|i| i["renderedFallback"] == true)
                }
            });
        let Some((page, image)) = page.zip(image) else {
            doc["audit"]["notes"]
                .as_array_mut()
                .unwrap()
                .push(json!(format!(
                    "listening_visual_missing:{task_id}，未能定位原卷图示，请核对原页"
                )));
            continue;
        };
        let rendered = image["renderedFallback"] == true;
        let real = Path::new(
            image["path"]
                .as_str()
                .ok_or("listening_figure_path_missing")?,
        )
        .canonicalize()
        .map_err(|e| e.to_string())?;
        if !real.starts_with(&real_dir) {
            return Err("listening_figure_outside_job".into());
        }
        let bytes = std::fs::read(real).map_err(|e| e.to_string())?;
        let (width, height, mime, ext) = if bytes.starts_with(&[0xff, 0xd8]) {
            let mut reader = jpeg_decoder::Decoder::new(bytes.as_slice());
            reader
                .read_info()
                .map_err(|e| format!("listening_figure_jpeg:{e}"))?;
            let info = reader.info().ok_or("listening_figure_size_missing")?;
            (
                u32::from(info.width),
                u32::from(info.height),
                "image/jpeg",
                "jpg",
            )
        } else {
            let reader = png::Decoder::new(bytes.as_slice())
                .read_info()
                .map_err(|e| format!("listening_figure_png:{e}"))?;
            (
                reader.info().width,
                reader.info().height,
                "image/png",
                "png",
            )
        };
        let hash = crate::hash_bytes(&bytes);
        let asset_id = format!("listening-page-{}", &hash[..16]);
        let anchor = json!({"sourceFileId":source.file_id,"pageIndex":page-1,"nodeIds":[],"extractionMode":if rendered {"pdf_rendered_crop"} else {"pdf_native"},"sourceHash":source.sha256});
        if !doc["assets"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["assetId"] == asset_id)
        {
            let relative = format!("assets/{asset_id}.{ext}");
            std::fs::create_dir_all(dir.join("assets")).map_err(|e| e.to_string())?;
            std::fs::write(dir.join(&relative), &bytes).map_err(|e| e.to_string())?;
            doc["assets"].as_array_mut().unwrap().push(json!({"assetId":asset_id,"kind":"raster_image","mime":mime,"relativePath":relative,"sha256":hash,"byteLength":bytes.len(),"widthPx":width,"heightPx":height,"extractionMode":if rendered {"page_crop"} else {"embedded"},"sourceAnchor":anchor,"altText":format!("Question paper illustration, page {page}")}));
        }
        let mut figure = json!({"type":"figure","id":format!("{task_id}-page-figure"),"assetId":asset_id,"sourceAnchors":[anchor],"provenanceStatus":"source","display":{"widthPercent":100}});
        if let Some(crop) = normalized_crop(&hint["crop"]).filter(|_| rendered) {
            figure["crop"] = json!(crop);
        } else if rendered {
            doc["audit"]["notes"]
                .as_array_mut()
                .unwrap()
                .push(json!(format!(
                "listening_visual_full_page:{task_id}，采用原卷第 {page} 页整页图，请核对裁剪范围"
            )));
        }
        let stimulus = &mut doc["taskGroups"][index]["stimulus"];
        if !stimulus.is_array() {
            *stimulus = json!([]);
        }
        stimulus.as_array_mut().unwrap().insert(0, figure);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_bounded_normalized_rectangles_are_used() {
        for invalid in [
            json!([-0.1, 0, 1, 1]),
            json!([0, 0, 0, 1]),
            json!([0.8, 0.5, 0.5, 0.2]),
            json!([10, 20, 300, 150]),
            json!([0, 1]),
        ] {
            assert!(normalized_crop(&invalid).is_none());
        }
        assert!(normalized_crop(&json!([0, 0, 1, 1])).is_some());
    }

    #[test]
    fn repeated_headings_and_unrelated_groups_do_not_guess_a_page() {
        let pages = vec![
            (1, "Questions 1-3 Label the map below".into()),
            (2, "Questions 1-3 Choose the letters".into()),
        ];
        assert_eq!(legacy_page(&pages, Some(1), true), None);
        assert_eq!(legacy_page(&pages, Some(9), false), None);
    }
}
