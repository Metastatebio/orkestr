# Glyphs of the WhatsApp table pictures

`glyphs.bin` holds small prebuilt images of letters, symbols and emoji. Core
draws table pictures from it, so the server needs no font file, no font
library and no fonts on the host. `apps/server/src/whatsapp/tables/glyphs/table_glyph_atlas.py` made it and describes its
layout.

| Font | Version | Used for | Licence |
| --- | --- | --- | --- |
| Noto Sans Regular, Bold | 2.015 | Latin (with Turkish and German), Greek, Cyrillic, punctuation, currency signs | SIL Open Font License 1.1 (`OFL.txt`) |
| DejaVu Sans | 2.37 | arrows, mathematical and other symbols | Bitstream Vera licence, DejaVu changes public domain (`DejaVu-LICENSE.txt`) |
| Noto Color Emoji | 2.051 | emoji and flags | SIL Open Font License 1.1 (`OFL.txt`) |

Noto Color Emoji: Copyright 2013, 2022 Google Inc.

To rebuild, put the four font files into one directory and run
`apps/server/src/whatsapp/tables/glyphs/table_glyph_atlas.py <directory> glyphs.bin`. A new file changes the pictures: check
the samples written by the test `sample_pictures`.
