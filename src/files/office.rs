//! Word and `PowerPoint` files, which are ZIP archives of XML.

use std::{
    collections::HashMap,
    fmt::Write,
    io::{Cursor, Read},
};

use quick_xml::{
    Reader, XmlVersion,
    events::{BytesStart, Event},
};
use zip::ZipArchive;

use super::extract::{check, damaged};

/// The most bytes of a part after it was unpacked.
const MAX_PART: u64 = 128 << 20;

type Archive<'a> = ZipArchive<Cursor<&'a [u8]>>;

pub fn text(data: &[u8]) -> Result<String, String> {
    let mut archive = ZipArchive::new(Cursor::new(data)).map_err(damaged)?;
    let has = |name: &str| archive.index_for_name(name).is_some();
    if has("word/document.xml") {
        return document(&mut archive);
    }
    if has("ppt/presentation.xml") {
        return slides(&mut archive);
    }
    Err(if has("xl/workbook.xml") || has("xl/workbook.bin") {
        "spreadsheets are not supported; save it as CSV"
    } else {
        "archives and files of this type are not supported"
    }
    .to_owned())
}

fn document(archive: &mut Archive<'_>) -> Result<String, String> {
    let mut text = String::new();
    for name in ["document", "footnotes", "endnotes"] {
        if let Some(part) = part(archive, &format!("word/{name}.xml"))? {
            paragraphs(&part, &mut text)?;
        }
    }
    Ok(text)
}

fn slides(archive: &mut Archive<'_>) -> Result<String, String> {
    const MAIN: &str = "ppt/presentation.xml";
    let main = part(archive, MAIN)?.unwrap_or_default();
    let targets = relations(archive, MAIN)?;
    let mut text = String::new();
    for (i, id) in slide_ids(&main)?.iter().enumerate() {
        let Some((_, name)) = targets.get(id) else {
            continue;
        };
        let _ = writeln!(text, "Slide {}", i + 1);
        if let Some(slide) = part(archive, name)? {
            paragraphs(&slide, &mut text)?;
        }
        let relations = relations(archive, name)?;
        let notes = relations
            .values()
            .find(|(kind, _)| kind.ends_with("/notesSlide"));
        if let Some((_, name)) = notes
            && let Some(part) = part(archive, name)?
        {
            let mut notes = String::new();
            paragraphs(&part, &mut notes)?;
            if !notes.trim().is_empty() {
                text.push_str("Notes: ");
                text.push_str(&notes);
            }
        }
        text.push('\n');
    }
    Ok(text)
}

/// An unpacked part, if the archive has it.
fn part(archive: &mut Archive<'_>, name: &str) -> Result<Option<String>, String> {
    let Some(index) = archive.index_for_name(name) else {
        return Ok(None);
    };
    let mut data = Vec::new();
    let part = archive.by_index(index).map_err(damaged)?;
    part.take(MAX_PART + 1)
        .read_to_end(&mut data)
        .map_err(damaged)?;
    if u64::try_from(data.len()).unwrap_or(u64::MAX) > MAX_PART {
        return Err("it is too large when unpacked".to_owned());
    }
    String::from_utf8(data).map(Some).map_err(damaged)
}

/// The kinds and names of the parts that another one refers to, by their ids in there.
fn relations(
    archive: &mut Archive<'_>,
    name: &str,
) -> Result<HashMap<String, (String, String)>, String> {
    let (folder, file) = name.rsplit_once('/').unwrap_or(("", name));
    let mut found = HashMap::new();
    let Some(part) = part(archive, &format!("{folder}/_rels/{file}.rels"))? else {
        return Ok(found);
    };
    each(&part, |event| {
        if let Event::Start(tag) | Event::Empty(tag) = event
            && tag.local_name().as_ref() == "Relationship"
        {
            let kind = attribute(&tag, "Type").unwrap_or_default();
            let target = attribute(&tag, "Target").unwrap_or_default();
            if let Some(id) = attribute(&tag, "Id") {
                found.insert(id, (kind, joined(folder, &target)));
            }
        }
        Ok(())
    })?;
    Ok(found)
}

/// The name of a part, which is relative to a folder unless it starts with a slash.
fn joined(folder: &str, target: &str) -> String {
    if let Some(name) = target.strip_prefix('/') {
        return name.to_owned();
    }
    let mut path: Vec<_> = folder.split('/').collect();
    for step in target.split('/') {
        match step {
            ".." => {
                path.pop();
            }
            "." => {}
            step => path.push(step),
        }
    }
    path.join("/")
}

/// The slides in the order in which they are shown.
fn slide_ids(main: &str) -> Result<Vec<String>, String> {
    let mut ids = Vec::new();
    each(main, |event| {
        if let Event::Start(tag) | Event::Empty(tag) = event
            && tag.local_name().as_ref() == "sldId"
        {
            // There is an `id` without a namespace too.
            let mut attributes = tag.attributes().flatten();
            let id = attributes.find(|a| a.key.as_ref().ends_with(":id"));
            ids.extend(id.map(|id| id.value.into_owned()));
        }
        Ok(())
    })?;
    Ok(ids)
}

fn attribute(tag: &BytesStart<'_>, name: &str) -> Option<String> {
    let attribute = tag.try_get_attribute(name).ok()??;
    let value = attribute.normalized_value(XmlVersion::Implicit1_0).ok()?;
    Some(value.into_owned())
}

fn each(xml: &str, mut see: impl FnMut(Event<'_>) -> Result<(), String>) -> Result<(), String> {
    let mut reader = Reader::from_str(xml);
    loop {
        match reader.read_event().map_err(damaged)? {
            Event::Eof => return Ok(()),
            event => see(event)?,
        }
    }
}

/// Adds the paragraphs and tables of a part. Word and `PowerPoint` have the same names for them, in
/// different namespaces.
fn paragraphs(xml: &str, text: &mut String) -> Result<(), String> {
    /// Which text does not count: numbers of slides, and what is there twice for old programs.
    const LEFT_OUT: [&str; 2] = ["fld", "Fallback"];
    let mut left_out = 0_usize;
    let mut is_text = false;
    // How many tables are around the current place.
    let mut tables = 0_usize;
    each(xml, |event| {
        match event {
            Event::Start(tag) => match tag.local_name().as_ref() {
                name if LEFT_OUT.contains(&name) => left_out += 1,
                "t" => is_text = left_out == 0,
                "tbl" => tables += 1,
                "numPr" => text.push_str("- "),
                _ => {}
            },
            Event::End(tag) => match tag.local_name().as_ref() {
                name if LEFT_OUT.contains(&name) => left_out = left_out.saturating_sub(1),
                "t" => is_text = false,
                // Cells stay in one line.
                "p" if tables > 0 => add_once(text, ' '),
                "p" => text.push('\n'),
                "tc" => text.push_str("| "),
                "tr" => {
                    text.truncate(text.trim_end_matches([' ', '|']).len());
                    text.push('\n');
                }
                "tbl" => tables = tables.saturating_sub(1),
                _ => {}
            },
            Event::Empty(tag) if left_out == 0 => match tag.local_name().as_ref() {
                "tab" => text.push('\t'),
                "br" | "cr" => text.push(if tables > 0 { ' ' } else { '\n' }),
                "noBreakHyphen" => text.push('-'),
                "buAutoNum" | "buChar" => text.push_str("- "),
                _ => {}
            },
            Event::Text(more) if is_text => text.push_str(&more.xml10_content()),
            Event::CData(more) if is_text => text.push_str(&more.xml10_content()),
            Event::GeneralRef(entity) if is_text => {
                let named = || quick_xml::escape::resolve_predefined_entity(&entity);
                match entity.resolve_char_ref().map_err(damaged)? {
                    Some(letter) => text.push(letter),
                    None => text.push_str(named().unwrap_or_default()),
                }
            }
            _ => {}
        }
        check(text)
    })
}

fn add_once(text: &mut String, letter: char) {
    if !text.ends_with([letter, '\n']) {
        text.push(letter);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::files::{docx, zip};

    #[test]
    fn a_document_keeps_its_paragraphs_lists_and_tables() {
        let run = |text: &str| format!("<w:r><w:t xml:space=\"preserve\">{text}</w:t></w:r>");
        let cell = |text: &str| format!("<w:tc><w:p>{}</w:p></w:tc>", run(text));
        let body = format!(
            "<w:p>{}{}<w:r><w:tab/><w:t>&lt;a&gt; &amp; &#268;</w:t></w:r></w:p>
             <w:p><w:pPr><w:numPr><w:ilvl w:val=\"0\"/></w:numPr></w:pPr>{}</w:p>
             <w:tbl><w:tr>{}{}</w:tr><w:tr>{}{}</w:tr></w:tbl>
             <w:p><w:del><w:r><w:delText>preč</w:delText></w:r></w:del>{}</w:p>
             <w:p><mc:AlternateContent><mc:Choice><w:t>raz</w:t></mc:Choice>
             <mc:Fallback><w:t>dva</w:t></mc:Fallback></mc:AlternateContent></w:p>",
            run("Žltý "),
            run("kôň"),
            run("bod"),
            cell("Meno"),
            cell("Vek"),
            cell("Ján"),
            cell("7"),
            run("koniec"),
        );
        assert_eq!(
            text(&docx(&body)).unwrap(),
            "Žltý kôň\t<a> & Č\n- bod\nMeno | Vek\nJán | 7\nkoniec\nraz\n"
        );
    }

    #[test]
    fn slides_come_in_their_order_with_notes() {
        let relation = |id: &str, kind: &str, target: &str| {
            format!("<Relationship Id=\"{id}\" Type=\"http://x.test/{kind}\" Target=\"{target}\"/>")
        };
        let relations = |of: &str| format!("<Relationships>{of}</Relationships>");
        let slide = |text: &str| {
            format!(
                "<p:sld><a:p><a:r><a:t>{text}</a:t></a:r><a:fld><a:t>9</a:t></a:fld></a:p></p:sld>"
            )
        };
        let two = relation("r1", "slide", "slides/slide1.xml")
            + &relation("r2", "slide", "/ppt/slides/slide2.xml");
        let data = zip(&[
            (
                "ppt/presentation.xml",
                "<p:presentation><p:sldIdLst><p:sldId id=\"256\" r:id=\"r2\"/><p:sldId id=\"257\" r:id=\"r1\"/><p:sldId id=\"258\" r:id=\"r9\"/></p:sldIdLst></p:presentation>",
            ),
            ("ppt/_rels/presentation.xml.rels", &relations(&two)),
            ("ppt/slides/slide1.xml", &slide("Posledná")),
            ("ppt/slides/slide2.xml", &slide("Prvá")),
            (
                "ppt/slides/_rels/slide2.xml.rels",
                &relations(&relation("r1", "notesSlide", "../notesSlides/n.xml")),
            ),
            ("ppt/notesSlides/n.xml", &slide("Usmievať sa")),
        ]);
        assert_eq!(
            text(&data).unwrap(),
            "Slide 1\nPrvá\nNotes: Usmievať sa\n\nSlide 2\nPosledná\n\n"
        );
    }

    #[test]
    fn other_archives_and_broken_ones_are_refused() {
        for (data, why) in [
            (zip(&[("xl/workbook.xml", "")]), "CSV"),
            (zip(&[("a.txt", "a")]), "archives"),
            (docx("<w:p></w:r>"), "damaged"),
            (docx("a")[..80].to_vec(), "damaged"),
        ] {
            let error = text(&data).unwrap_err();
            assert!(error.contains(why), "{error}");
        }
    }

    #[test]
    fn a_bomb_is_refused_before_it_is_unpacked_completely() {
        let zeros = "0".repeat(usize::try_from(MAX_PART).unwrap() + 1);
        let bomb = zip(&[("word/document.xml", &zeros)]);
        assert!(bomb.len() < 1 << 20);
        let error = text(&bomb).unwrap_err();
        assert!(error.contains("too large"), "{error}");
        // Much text in one part.
        let long = format!("<w:t>{}</w:t>", "a".repeat(super::super::MAX_TEXT + 1));
        let error = text(&docx(&long)).unwrap_err();
        assert!(error.contains("more than 20 MiB"), "{error}");
    }
}
