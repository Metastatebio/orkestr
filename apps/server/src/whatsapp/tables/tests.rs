use super::*;

const ORDERS: &str = "Here is the overview.\n\n### Bestellungen für İzmir\n\n\
| Kunde | Bestellt am | Menge | Betrag | Status |\n\
|---|---|---:|---:|---|\n\
| Bäckerei Müller | 12.11.2026 | 1.200 | 3.450,50 € | ✅ geliefert |\n\
| Çiçekçi Gülşen | 14.11.2026 | 35 | 189,90 € | 🟡 unterwegs, Übergabe an der Hintertür nach 14:00 Uhr |\n\
| Groß & Söhne | 15.11.2026 | 7 | -12,00 € | ❌ storniert |\n\
| [Işık Kırtasiye](https://example.org/isik) | 16.11.2026 | 410 | 2.075,00 € | ⚠️ offen 🇹🇷 |\n\n\
Tell me what to do next.";

fn same(text: &str) -> String {
    text.to_owned()
}

fn converted(text: &str) -> Converted {
    convert(text, 7, Duration::from_secs(60), &same).expect("converted")
}

fn names(converted: &Converted) -> Vec<&str> {
    converted.files.iter().map(|f| &*f.filename).collect()
}

fn size(png: &[u8]) -> (u32, u32) {
    let number = |at: usize| u32::from_be_bytes(png[at..at + 4].try_into().unwrap());
    (number(16), number(20))
}

/// The unpacked parts of a workbook, read through its local headers.
fn parts(xlsx: &[u8]) -> Vec<(String, String)> {
    use std::io::Read;
    let half = |at: usize| u16::from_le_bytes(xlsx[at..at + 2].try_into().unwrap()) as usize;
    let word = |at: usize| u32::from_le_bytes(xlsx[at..at + 4].try_into().unwrap()) as usize;
    let mut parts = Vec::new();
    let mut at = 0;
    while xlsx[at..].starts_with(b"PK\x03\x04") {
        let (packed, name) = (word(at + 18), half(at + 26));
        let data = at + 30 + name;
        let mut text = String::new();
        flate2::read::DeflateDecoder::new(&xlsx[data..data + packed])
            .read_to_string(&mut text)
            .unwrap();
        assert_eq!(text.len(), word(at + 22));
        let name = String::from_utf8(xlsx[at + 30..data].to_vec()).unwrap();
        parts.push((name, text));
        at = data + packed;
    }
    parts
}

fn part(converted: &Converted, name: &str) -> String {
    let parts = parts(&converted.files.last().unwrap().bytes);
    let found = parts.into_iter().find(|(part, _)| part == name);
    found.unwrap_or_else(|| panic!("{name}")).1
}

#[test]
fn a_table_becomes_a_picture_a_workbook_and_one_line() {
    let out = converted(ORDERS);
    assert_eq!(
        out.text,
        "Here is the overview.\n\n### Bestellungen für İzmir\n\n\
         📊 Table: picture and Excel file\n\
         • Işık Kırtasiye: https://example.org/isik\n\n\
         Tell me what to do next."
    );
    assert_eq!(
        names(&out),
        ["Bestellungen für İzmir.png", "Bestellungen für İzmir.xlsx"]
    );
    assert_eq!(out.files[0].media_type, PNG);
    assert_eq!(out.files[1].media_type, XLSX);
    let (width, height) = size(&out.files[0].bytes);
    assert!(
        (600..=1_300).contains(&width) && (200..=700).contains(&height),
        "{width}x{height}"
    );
    // The same text gives the same bytes.
    assert_eq!(converted(ORDERS), out);
}

#[test]
fn the_workbook_holds_numbers_texts_and_links() {
    let out = converted(ORDERS);
    let sheet = part(&out, "xl/worksheets/sheet1.xml");
    // Nothing in its own column shows whether "1.200" is 1200 or 1.2.
    assert!(sheet.contains(">1.200</t>") && sheet.contains("<v>410</v>"));
    assert!(sheet.contains("<v>3450.5</v>") && sheet.contains("<v>-12</v>"));
    assert!(sheet.contains(">12.11.2026</t>"), "dates stay text");
    assert!(sheet.contains("<hyperlink ref=\"A5\" r:id=\"rId1\"/>"));
    assert!(sheet.contains("state=\"frozen\""));
    let links = part(&out, "xl/worksheets/_rels/sheet1.xml.rels");
    assert!(links.contains("Target=\"https://example.org/isik\" TargetMode=\"External\""));
    assert!(part(&out, "xl/styles.xml").contains("#,##0.00 &quot;€&quot;"));
    assert!(part(&out, "xl/workbook.xml").contains("name=\"Bestellungen für İzmir\""));
}

#[test]
fn nothing_becomes_a_formula() {
    let out = converted(
        "| a | b |\n|---|---|\n| =1+1 | +49 |\n| -A1 | @SUM(A1) |\n| =HYPERLINK(\"x\") | `_x0041_` |",
    );
    let sheet = part(&out, "xl/worksheets/sheet1.xml");
    assert!(!sheet.contains("<f>") && !sheet.contains("<v>"));
    for text in [
        "=1+1",
        "+49",
        "-A1",
        "@SUM(A1)",
        "=HYPERLINK(&quot;x&quot;)",
    ] {
        assert!(
            sheet.contains(&format!(
                "s=\"2\" t=\"inlineStr\"><is><t xml:space=\"preserve\">{text}</t>"
            )),
            "{text}"
        );
    }
    assert!(sheet.contains("_x005F_x0041_"));
}

#[test]
fn several_tables_are_numbered_and_share_one_workbook() {
    let table = "| a | b |\n|---|---|\n| 1 | 2 |\n";
    let out = converted(&format!(
        "# Q: 1/2?\n{table}\n# Q: 1/2?\n{table}and text\n\n{table}"
    ));
    assert_eq!(
        out.text,
        "# Q: 1/2?\n📊 Table 1: picture and Excel file\n\n# Q: 1/2?\n\
         📊 Table 2: picture and Excel file\n\nand text\n\n📊 Table 3: picture and Excel file\n"
    );
    assert_eq!(
        names(&out),
        ["Q 1 2.png", "Q 1 2 2.png", "Q 1 2 3.png", "Q 1 2.xlsx"]
    );
    let workbook = part(&out, "xl/workbook.xml");
    assert!(workbook.contains("name=\"Q 1 2\"") && workbook.contains("name=\"Q 1 2 3\""));
}

#[test]
fn text_without_a_table_and_code_stay_as_they_are() {
    for text in [
        "No table, just a | pipe.",
        "```\n| a | b |\n|---|---|\n| 1 | 2 |\n```",
        "",
    ] {
        assert_eq!(convert(text, 7, TIME, &same), None, "{text}");
    }
    assert_eq!(convert(ORDERS, 0, TIME, &same), None);
    assert_eq!(convert(ORDERS, 7, Duration::ZERO, &same), None);
}

fn long_table(rows: usize) -> String {
    let mut text = String::from("## Stock\n\n| No. | Item | Count |\n|---|---|---|\n");
    for row in 1..=rows {
        text.push_str(&format!("| {row} | Item number {row} | {} |\n", row * 7));
    }
    text
}

#[test]
fn long_tables_continue_in_more_pictures_up_to_the_limit() {
    let out = converted(&long_table(60));
    assert!(
        (2..=6).contains(&(out.files.len() - 1)),
        "{:?}",
        names(&out)
    );
    for file in &out.files[..out.files.len() - 1] {
        let (width, height) = size(&file.bytes);
        assert!(width <= 1_600 && height <= 1_640, "{width}x{height}");
    }
    let out = converted(&long_table(600));
    assert_eq!(names(&out), ["Stock.xlsx"]);
    assert!(out.text.contains("Table: Excel file only, no picture"));
    // One place left: the workbook takes it.
    let out = convert(&long_table(3), 1, Duration::from_secs(60), &same).unwrap();
    assert_eq!(names(&out), ["Stock.xlsx"]);
}

#[test]
fn wide_tables_are_split_by_columns() {
    let row = |cell: &str| format!("|{}\n", format!(" {cell} |").repeat(16));
    let text = format!(
        "{}{}{}",
        row("Quarterly revenue"),
        row("---"),
        row("Straßenbahnhaltestelle")
    );
    let out = converted(&text);
    assert!(out.files.len() > 2, "{:?}", names(&out));
    for file in &out.files[..out.files.len() - 1] {
        assert!(size(&file.bytes).0 <= 1_600);
    }
}

#[test]
fn a_script_without_glyphs_goes_to_excel_and_one_odd_character_is_drawn() {
    let out = converted("| 名前 | 値段 |\n|---|---|\n| りんご | 100 |");
    assert_eq!(names(&out), ["Table.xlsx"]);
    let out = converted("| Name | Price |\n|---|---|\n| Apple 中 and pear | 100 |");
    assert_eq!(names(&out), ["Table.png", "Table.xlsx"]);
}

#[test]
fn the_scrub_reaches_titles_cells_names_and_links() {
    let hide = |text: &str| text.replace("hidden", "shown");
    let text = "## hidden list\n\n| a | hidden head |\n|---|---|\n| hidden cell | [hidden](https://example.org/hidden) |";
    let out = convert(text, 7, Duration::from_secs(60), &hide).unwrap();
    assert_eq!(names(&out), ["shown list.png", "shown list.xlsx"]);
    let parts = parts(&out.files[1].bytes);
    assert!(parts.iter().all(|(_, text)| !text.contains("hidden")));
    assert!(parts.iter().any(|(_, text)| text.contains("shown cell")));
    let table = out.text.split_once('\n').unwrap().1;
    assert!(!table.contains("hidden"), "{table}");
    // The picture shows what the replaced text would show.
    assert_eq!(out.files[0], converted(&hide(text)).files[0]);
}

#[test]
fn the_scrub_reaches_what_shows_only_without_markdown() {
    // Each pass opens one more layer, as with an encoded path.
    let hide = |text: &str| match text.contains("%2F") {
        true => text.replace("%2F", "/"),
        false => text.replace("/secret/", "-"),
    };
    for cell in [
        "%2Fsecret%2Fa",
        "/sec**ret**/a",
        "`/secret/`a",
        "/se\\cret/a",
    ] {
        let text = format!("| a | b |\n|---|---|\n| {cell} | x |");
        let out = convert(&text, 7, Duration::from_secs(60), &hide).unwrap();
        let sheet = part(&out, "xl/worksheets/sheet1.xml");
        assert!(!sheet.contains("/secret/"), "{cell}: {sheet}");
    }
}

#[test]
fn a_long_cell_is_whole() {
    let text = format!("| a |\n|---|\n| {} |", "x".repeat(32_100));
    let out = converted(&text);
    let sheet = part(&out, "xl/worksheets/sheet1.xml");
    assert!(sheet.contains(&"x".repeat(32_100)));
    assert_eq!(out.source, text);
}

#[test]
fn a_reply_prefix_stays_and_links_are_limited() {
    let mut text = String::from("Bot: | Job | Link |\n|---|---|\n");
    for n in 0..12 {
        text.push_str(&format!("| Job {n} | https://example.org/{n} |\n"));
    }
    let out = converted(&text);
    assert!(out
        .text
        .starts_with("Bot:\n📊 Table: picture and Excel file\n• Job 0: https://example.org/0\n"));
    assert!(out.text.contains("• 2 more links in the Excel file"));
}

/// The largest reply Core stores is 32 KiB: it must stay well inside [`TIME`]
/// in a release build; a test build gets more room.
#[test]
fn the_largest_reply_is_converted_in_time() {
    let mut text = String::from("| a | b | c |\n|---|---|---|\n");
    while text.len() < 32 * 1024 - 200 {
        text.push_str(
            "| Some words in a cell that wrap | 1.234,50 € | more words, and an emoji ✅ |\n",
        );
    }
    // The second one needs many pictures.
    let words = "Words in a cell | 1.234,50 € | more words, and an emoji ✅ | ".repeat(3);
    let pictures = format!(
        "{}\n{}\n{}",
        "| a ".repeat(9),
        "|---".repeat(9),
        format!("| {words}\n").repeat(44)
    );
    for (text, files) in [(text, 1), (pictures, 6)] {
        let started = Instant::now();
        let out = converted(&text);
        let took = started.elapsed();
        eprintln!("largest reply: {} files in {took:?}", out.files.len());
        assert_eq!(out.files.len(), files);
        assert!(took < Duration::from_secs(30), "{took:?}");
    }
}

/// Write the sample pictures to `ORKESTR_TABLE_SAMPLES` when it names a directory.
#[test]
fn sample_pictures() {
    let Some(dir) = std::env::var_os("ORKESTR_TABLE_SAMPLES").map(std::path::PathBuf::from) else {
        return;
    };
    let wide = "**Projects**\n\n| Project | Lead | Start | Budget | Spent | Share | Risk | Next step |\n|---|---|---|---|---|---|:---:|---|\n\
        | Solar roof for the workshop | Ayşe Yılmaz | 2026-03-01 | $12,500.00 | $9,310.25 | 74.5% | 🟢 | Order the inverter and book the electrician for the final connection |\n\
        | New web shop | Jörg Weiß | 2026-05-15 | $48,000.00 | $51,220.00 | 106.7% | 🔴 | Decide: cut the catalogue import or raise the budget |\n\
        | Archive move | Zoë Ćosić | 2026-09-30 | $3,200.00 | $0.00 | 0.0% | 🟡 | `label_boxes.py` → print → ship |\n";
    for (name, text) in [
        ("orders", ORDERS.to_owned()),
        ("projects", wide.to_owned()),
        ("stock", long_table(60)),
    ] {
        for (index, file) in converted(&text).files.iter().enumerate() {
            let extension = file.filename.rsplit('.').next().unwrap();
            std::fs::write(
                dir.join(format!("{name}-{}.{extension}", index + 1)),
                &file.bytes,
            )
            .unwrap();
        }
    }
}
