# File viewer

Preview on an attached file opens a full-screen viewer (`apps/ui/assets/preview/`) with Close,
Download, Share where the browser can share files, and the previous and next file of
the same answer. The bytes are fetched, decrypted and verified in the browser by the
attachment clients; the viewer only sees the verified result. Seeking in a video
therefore reads the local copy and needs no range requests to Core.

The Files panel opens files of the chat's folder in the same viewer, straight from the
server, with the folder's other files as previous and next. The server serves files up to
25 MiB; of a larger text only the beginning is shown.

The browser's Back, or the back gesture of a phone, leaves an opened ZIP entry and then
the viewer. PDF, JSON, Markdown and Excel sheets are parsed in workers that end when the file is
closed; Word and PowerPoint are read and drawn in small steps. A slow file cannot block Close.

The first bytes of a file decide how it is shown, then its name, then its declared type.

| File | View |
|---|---|
| PDF | All pages, zoom, page number, password prompt. PDF.js parses in a worker; only pages near the screen are drawn |
| ZIP | Files with sizes and a filter; each opens in the same viewer, also a ZIP inside a ZIP |
| Pictures | Zoom by pinch, double tap or buttons. HEIC and TIFF only where the browser supports them |
| Video, audio | The browser's player |
| Text, code, logs, JSON | Wrapping and search; JSON is indented without changing a value |
| CSV, TSV | Table with a fixed header; a tap shows a whole cell |
| Markdown | Formatted; HTML inside it stays text |
| HTML | A frame without scripts, origin, links or network |
| Excel (xlsx, xlsm) | Each sheet as a table, without hidden rows and columns; formulas as their saved result, or the formula itself |
| Word (docx, docm) | Text, headings, lists, tables, pictures and footnotes in reading layout |
| PowerPoint (pptx, pptm) | Text, tables and pictures of each slide, without its design |
| Anything else | Text if it reads as text, otherwise its first bytes and Download |

Excel numbers follow their format if every part of it is supported. Dates read
year-month-day. A cell with any other format, such as fractions, conditions, AM/PM or
minutes without hours, shows its raw value, and a line above the table
says how many cells and where the first is. Merged cells and right-to-left sheets are named
there too. Links stay links to web and mail addresses only; where a label reads like another
address, the real host follows it.

## Limits

They protect the memory of a phone. Where showing more is safe, a button does so.

| Limit | Value | Beyond it |
|---|---|---|
| File, or unpacked ZIP entry | 100 MiB | Show anyway |
| Text or table | first 32 MiB | Show all |
| Picture | 100 megapixels | Show anyway |
| SVG | 10 MiB | Download |
| Table | 500,000 rows, 200 columns | The first ones, with a note |
| ZIP list | 100,000 files, 64 MiB table of contents | The first ones, or Download |
| Drawn PDF page | 10 megapixels | Drawn less sharp |
| Picture inside a PDF | 50 megapixels; over 10 a smaller copy is drawn | Left out with a note, Show anyway |
| JSON when indented | 32 million characters, 10 seconds | Shown as it is written |
| Excel sheet | 1,048,576 rows, 3 million filled cells, 48 million characters, 60 seconds | The first cells, with a note; then the table limits |
| Word | 50,000 paragraphs, 20 MiB of XML | The first ones, with a note; or Download |
| PowerPoint | 1,000 slides, 2 MiB of XML in one | The others are shown |
| Markdown | 2 million characters, 10 seconds | Shown as text |
| Download in a browser that cannot write to a chosen file | 512 MiB | A browser with a save dialog |

A ZIP entry is unpacked when it is opened, in memory, and stops as soon as it exceeds
the size the archive declares for it. The declared size is what the 100 MiB limit checks.

## Untrusted content

- File text reaches the page as text nodes, never as HTML.
- HTML files are shown in a frame with an empty `sandbox` attribute and their own policy
  (`default-src 'none'`); scripts, links and network addresses are also removed first.
- SVG pictures come from a `data:` address, which has no rights on this site if opened alone.
- Office macros, embedded objects and pictures from an address are never read. A file with XML
  definitions (`<!DOCTYPE`) is refused.
- PDF scripts, forms and links are not active. The scripting part of PDF.js is not shipped.

A content policy in front of the app needs `script-src 'self' 'wasm-unsafe-eval'`,
`img-src blob: data:`, `media-src blob:` and `style-src 'unsafe-inline'`. Only
`media-src blob:` goes beyond what the app needed before the viewer; it covers video and audio.

## Packages

`pdfjs-dist` 6.5.438 (Apache-2.0, with fonts, character maps, a colour profile and decoders under their own
licences) and `marked` 18.4.4 (MIT), pinned in `checks/ci/browser-dependencies`. They are part of
the bundle, loaded when a file needs them, and never fetched from elsewhere. The licence
texts are in the bundle as `file_preview_licenses.html`.
