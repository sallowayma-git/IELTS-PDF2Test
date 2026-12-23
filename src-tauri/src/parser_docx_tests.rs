use super::*;
use std::io::{Cursor, Write};
use zip::{write::SimpleFileOptions, CompressionMethod, ZipWriter};

const W: &str = "http://schemas.openxmlformats.org/wordprocessingml/2006/main";

fn parse(body: &str, numbering: &str) -> (Vec<DocxRawBlock>, Vec<String>) {
    let document = format!(r#"<w:document xmlns:w="{W}"><w:body>{body}</w:body></w:document>"#);
    let catalog = if numbering.is_empty() {
        DocxNumberingCatalog::default()
    } else {
        DocxNumberingCatalog::parse(numbering_part(numbering).as_bytes()).unwrap()
    };
    let mut warnings = Vec::new();
    let blocks =
        parse_docx_document_xml(document.as_bytes(), &HashMap::new(), &catalog, &mut warnings)
            .unwrap();
    (blocks, warnings)
}

fn texts(body: &str, numbering: &str) -> Vec<String> {
    parse(body, numbering)
        .0
        .into_iter()
        .map(|block| block.text)
        .collect()
}

fn numbering_part(inner: &str) -> String {
    format!(r#"<w:numbering xmlns:w="{W}">{inner}</w:numbering>"#)
}

fn level(ilvl: u32, format: &str, text: &str, start: u32) -> String {
    format!(
        r#"<w:lvl w:ilvl="{ilvl}"><w:start w:val="{start}"/><w:numFmt w:val="{format}"/><w:lvlText w:val="{text}"/></w:lvl>"#
    )
}

fn item(num_id: u32, ilvl: u32, text: &str) -> String {
    let run = if text.is_empty() {
        String::new()
    } else {
        format!("<w:r><w:t>{text}</w:t></w:r>")
    };
    format!(
        r#"<w:p><w:pPr><w:numPr><w:ilvl w:val="{ilvl}"/><w:numId w:val="{num_id}"/></w:numPr></w:pPr>{run}</w:p>"#
    )
}

fn para(runs: &str) -> String {
    format!("<w:p>{runs}</w:p>")
}

fn run(text: &str) -> String {
    format!(r#"<w:r><w:t xml:space="preserve">{text}</w:t></w:r>"#)
}

fn underlined(content: &str) -> String {
    format!(r#"<w:r><w:rPr><w:u w:val="single"/></w:rPr>{content}</w:r>"#)
}

fn space_blank() -> String {
    underlined(r#"<w:t xml:space="preserve">          </w:t>"#)
}

#[test]
fn entity_and_character_references_survive() {
    let body = para(&run("R&amp;D &lt;5 &gt;2 &quot;x&quot; it&#x2019;s &#233;"));
    assert_eq!(texts(&body, ""), vec!["R&D <5 >2 \"x\" it\u{2019}s \u{e9}"]);
}

#[test]
fn lists_sharing_an_abstract_definition_continue_and_start_override_restarts() {
    let numbering = format!(
        r#"<w:abstractNum w:abstractNumId="0">{}{}</w:abstractNum>
        <w:num w:numId="1"><w:abstractNumId w:val="0"/></w:num>
        <w:num w:numId="2"><w:abstractNumId w:val="0"/></w:num>
        <w:num w:numId="3"><w:abstractNumId w:val="0"/><w:lvlOverride w:ilvl="0"><w:startOverride w:val="27"/></w:lvlOverride></w:num>"#,
        level(0, "decimal", "%1.", 1),
        level(1, "lowerRoman", "%1(%2)", 1),
    );
    let body = [
        item(1, 0, "one"),
        item(1, 0, "two"),
        item(2, 0, "three"),
        item(2, 1, "sub"),
        item(2, 0, ""),
        item(2, 0, "five"),
        item(3, 0, "restarted"),
        item(3, 0, "next"),
    ]
    .concat();
    assert_eq!(
        texts(&body, &numbering),
        vec![
            "1. one",
            "2. two",
            "3. three",
            "3(i) sub",
            "4.",
            "5. five",
            "27. restarted",
            "28. next"
        ]
    );
}

#[test]
fn text_boxes_keep_the_host_paragraph_and_are_read_once() {
    let boxed = |text: &str| format!("<w:txbxContent>{}</w:txbxContent>", para(&run(text)));
    let body = para(&format!(
        r#"{}<w:r><mc:AlternateContent><mc:Choice Requires="wps"><w:drawing>{}</w:drawing></mc:Choice><mc:Fallback><w:pict>{}</w:pict></mc:Fallback></mc:AlternateContent></w:r>{}"#,
        run("Host "),
        boxed("Boxed"),
        boxed("Boxed"),
        run("paragraph"),
    ));
    assert_eq!(texts(&body, ""), vec!["Host paragraph", "Boxed"]);
}

#[test]
fn fallback_is_used_when_the_choice_has_nothing_readable() {
    let body = para(
        r#"<w:r><mc:AlternateContent><mc:Choice Requires="w16se"><w16se:symEx w16se:char="1F600"/></mc:Choice><mc:Fallback><w:t>ok</w:t></mc:Fallback></mc:AlternateContent></w:r>"#,
    );
    assert_eq!(texts(&body, ""), vec!["ok"]);
}

#[test]
fn nested_table_keeps_the_outer_rows() {
    let cell = |content: &str| format!("<w:tc>{content}</w:tc>");
    let row = |cells: &str| format!("<w:tr>{cells}</w:tr>");
    let inner = format!(
        "<w:tbl>{}</w:tbl>",
        row(&(cell(&para(&run("in-a"))) + &cell(&para(&run("in-b")))))
    );
    let body = format!(
        "<w:tbl>{}{}</w:tbl>",
        row(&cell(&para(&run("first row")))),
        row(&cell(&(para(&run("before")) + &inner + &para(&run("after")))))
    );
    let blocks = parse(&body, "").0;
    assert_eq!(blocks.len(), 1);
    assert_eq!(blocks[0].text, "first row\nbefore in-a in-b after");
}

#[test]
fn underlined_whitespace_becomes_a_blank() {
    let body = [
        para(&[run("Name: "), space_blank()].concat()),
        para(&[run("costs "), underlined("<w:tab/><w:tab/>"), run(" pounds")].concat()),
        para(&[run("The"), space_blank(), run("."),].concat()),
        para(&[run("in "), underlined(r#"<w:t xml:space="preserve">    9    </w:t>"#)].concat()),
        para(
            &[
                underlined("<w:t>not</w:t>"),
                underlined(r#"<w:t xml:space="preserve"> </w:t>"#),
                underlined("<w:t>only</w:t>"),
            ]
            .concat(),
        ),
    ]
    .concat();
    assert_eq!(
        texts(&body, ""),
        vec![
            "Name: ____",
            "costs ____ pounds",
            "The ____.",
            "in 9 ____",
            "not only"
        ]
    );
}

#[test]
fn hyphens_symbols_and_tracked_moves() {
    let body = para(
        &[
            run("well"),
            "<w:r><w:noBreakHyphen/></w:r>".to_string(),
            run("kno"),
            "<w:r><w:softHyphen/><w:lastRenderedPageBreak/></w:r>".to_string(),
            run("wn "),
            r#"<w:r><w:sym w:font="Symbol" w:char="F0B0"/></w:r>"#.to_string(),
            r#"<w:moveFrom w:id="1"><w:r><w:t>moved</w:t><w:tab/></w:r></w:moveFrom>"#.to_string(),
            r#"<w:del w:id="2"><w:r><w:delText>gone</w:delText><w:br/></w:r></w:del>"#.to_string(),
            r#"<w:moveTo w:id="3"><w:r><w:t> moved</w:t></w:r></w:moveTo>"#.to_string(),
        ]
        .concat(),
    );
    assert_eq!(texts(&body, ""), vec!["well-known \u{b0} moved"]);

    let (blocks, warnings) = parse(
        &para(r#"<w:r><w:sym w:font="Wingdings 2" w:char="F099"/></w:r>"#),
        "",
    );
    assert_eq!(blocks[0].text, "\u{fffd}");
    assert_eq!(warnings.len(), 1);
}

#[test]
fn manual_line_breaks_split_only_before_a_new_item() {
    let br = "<w:r><w:br/></w:r>".to_string();
    let body = para(
        &[
            run("1. The first statement."),
            br.clone(),
            run("2. The second statement which wraps"),
            br.clone(),
            run("onto another line."),
            br.clone(),
            run("A. An option"),
            br,
            run("A man said so."),
        ]
        .concat(),
    );
    assert_eq!(
        texts(&body, ""),
        vec![
            "1. The first statement.",
            "2. The second statement which wraps onto another line.",
            "A. An option A man said so."
        ]
    );
}

fn docx_bytes(document_body: &str, numbering: &str) -> Vec<u8> {
    let content_types = r#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/><Override PartName="/word/numbering.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.numbering+xml"/></Types>"#;
    let rels = r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/></Relationships>"#;
    let document =
        format!(r#"<w:document xmlns:w="{W}"><w:body>{document_body}</w:body></w:document>"#);
    let numbering = numbering_part(numbering);
    let mut output = Cursor::new(Vec::new());
    let mut writer = ZipWriter::new(&mut output);
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
    for (path, text) in [
        ("[Content_Types].xml", content_types),
        ("_rels/.rels", rels),
        ("word/document.xml", document.as_str()),
        ("word/numbering.xml", numbering.as_str()),
    ] {
        writer.start_file(path, options).unwrap();
        writer.write_all(text.as_bytes()).unwrap();
    }
    writer.finish().unwrap();
    output.into_inner()
}

/// Real local pipeline (import job, parse, grammar) over a teacher-style DOCX:
/// auto-numbered TFNG statements followed by underlined-space completion blanks.
#[test]
fn local_pipeline_reads_auto_numbered_tfng_and_underlined_blanks() {
    use crate::product_chain::{chain_job, temp_root};

    let numbering = format!(
        r#"<w:abstractNum w:abstractNumId="0">{}</w:abstractNum>
        <w:num w:numId="1"><w:abstractNumId w:val="0"/></w:num>
        <w:num w:numId="2"><w:abstractNumId w:val="0"/></w:num>"#,
        level(0, "decimal", "%1.", 1),
    );
    let plain = |text: &str| para(&run(text));
    let body = [
        plain("READING PASSAGE 1"),
        plain("The history of R&amp;D"),
        plain("Research laboratories spread quickly during the last century. Early firms hired chemists, and later engineers joined them to test materials for new products."),
        plain("Funding came from industry and from governments, and the results changed how people lived and worked in many countries."),
        plain("Questions 1-3"),
        plain("Do the following statements agree with the information given in Reading Passage 1?"),
        plain("Write TRUE, FALSE or NOT GIVEN."),
        item(1, 0, "Laboratories spread slowly."),
        item(1, 0, "Early firms hired chemists."),
        item(1, 0, "Governments paid nothing."),
        plain("Questions 4-5"),
        plain("Complete the sentences below."),
        plain("Choose ONE WORD ONLY from the passage for each answer."),
        para(
            &[
                r#"<w:pPr><w:numPr><w:ilvl w:val="0"/><w:numId w:val="2"/></w:numPr></w:pPr>"#
                    .to_string(),
                run("Engineers joined to test "),
                space_blank(),
                run("."),
            ]
            .concat(),
        ),
        para(
            &[
                r#"<w:pPr><w:numPr><w:ilvl w:val="0"/><w:numId w:val="2"/></w:numPr></w:pPr>"#
                    .to_string(),
                run("Funding came from "),
                space_blank(),
                run(" and governments."),
            ]
            .concat(),
        ),
    ]
    .concat();
    let bytes = docx_bytes(&body, &numbering);

    let root = temp_root("docx-numbered");
    crate::util::ensure_app_dirs(&root).unwrap();
    let mut job = chain_job("Teacher DOCX");
    let job_root = crate::util::job_dir(&root, &job.job_id);
    crate::util::ensure_job_dirs(&job_root).unwrap();
    fs::write(job_root.join("uploads").join("teacher.docx"), &bytes).unwrap();
    job.source_files.push(SourceFile {
        file_id: "file-docx".to_string(),
        original_name: "teacher.docx".to_string(),
        stored_name: "teacher.docx".to_string(),
        file_type: "docx".to_string(),
        sha256: hash_bytes(&bytes),
        size_bytes: bytes.len() as u64,
        role: "MainQuestion".to_string(),
        imported_at: Utc::now(),
    });
    crate::job_store::save_job(&root, &job).unwrap();
    crate::auto_pipeline::run_auto_pipeline_core(
        &root,
        &job.job_id,
        Some(crate::AutoPipelineInput {
            profile_id: None,
            confidence_threshold: Some(0.85),
            parse_mode: None,
            execution_mode: Some("localOnly".to_string()),
            target: Some("editableDraft".to_string()),
            allow_overwrite: Some(true),
        }),
    )
    .unwrap();

    let authoring: Value =
        serde_json::from_slice(&fs::read(job_root.join("authoring-ir.json")).unwrap()).unwrap();
    assert_eq!(authoring["passage"]["title"], "The history of R&D");
    let groups = authoring["groups"].as_array().unwrap();
    let summary = groups
        .iter()
        .map(|group| {
            let questions = group["questions"]
                .as_array()
                .unwrap()
                .iter()
                .map(|question| {
                    format!(
                        "{} {}",
                        question["displayNumber"].as_str().unwrap(),
                        question["prompt"].as_str().unwrap()
                    )
                })
                .collect::<Vec<_>>();
            (group["kind"].as_str().unwrap(), questions)
        })
        .collect::<Vec<_>>();
    assert_eq!(
        summary,
        vec![
            (
                "true_false_not_given",
                vec![
                    "1 Laboratories spread slowly.".to_string(),
                    "2 Early firms hired chemists.".to_string(),
                    "3 Governments paid nothing.".to_string(),
                ]
            ),
            (
                "sentence_completion",
                vec![
                    "4 Engineers joined to test ____.".to_string(),
                    "5 Funding came from ____ and governments.".to_string(),
                ]
            ),
        ]
    );
}
