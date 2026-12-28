#!/usr/bin/env python3
"""Build glyphs.bin, the letters and emoji of the WhatsApp table pictures.

    pip install pillow fonttools
    table_glyph_atlas.py <font directory> <output file>

The font directory holds the files of FONTS. Core never runs this script: the
result is committed, so a build needs neither fonts nor Python. README.md
names the fonts, their versions and their licences.

Layout (zlib, little-endian): "OWG1", u16 ascent, u16 descent, u32 glyph count,
u32 palette length and that many RGB triples, then one 12-byte record per glyph
sorted by (code, face): u32 code, u8 face, i8 left, i8 top, u8 width, u8 height,
u8 advance, u16 zero; then the pixels in the same order. Faces 0 and 1 (regular,
bold) take one 4-bit coverage per pixel, two per byte, rows not padded; face 2
(emoji) takes one palette index per pixel, 0 for transparent. A flag has the code
0xF0000 + 26 * first letter + second letter.
"""
import struct, sys, zlib
from pathlib import Path

from fontTools.ttLib import TTFont
from PIL import Image, ImageDraw, ImageFont

FONTS = ("NotoSans-Regular.ttf", "NotoSans-Bold.ttf", "DejaVuSans.ttf", "NotoColorEmoji.ttf")
SIZE = 28
EMOJI = 30
TEXT = [(0x20, 0x7E), (0xA0, 0x24F), (0x2B0, 0x36F), (0x370, 0x3FF), (0x400, 0x52F),
        (0x1E00, 0x1EFF), (0x2010, 0x2027), (0x2030, 0x205E), (0x2070, 0x209C), (0x20A0, 0x20C0),
        (0x2100, 0x218B)]
SYMBOLS = [(0x2190, 0x21FF), (0x2200, 0x22FF), (0x2300, 0x23FF), (0x2460, 0x2473), (0x2500, 0x25FF),
           (0x2600, 0x27BF), (0x2B00, 0x2B59)]
PICTURES = [(0x203C, 0x203C), (0x2049, 0x2049), (0x2139, 0x2139), (0x231A, 0x231B), (0x23E9, 0x23FA),
            (0x25FB, 0x25FE), (0x2600, 0x27BF), (0x2B1B, 0x2B1C), (0x2B50, 0x2B50), (0x2B55, 0x2B55),
            (0x1F300, 0x1F64F), (0x1F680, 0x1F6FF), (0x1F7E0, 0x1F7EB), (0x1F900, 0x1F9FF),
            (0x1FA70, 0x1FAFF)]
# Drawn as text unless an emoji selector follows; these are emoji by default here.
FLAGS = ("AE AR AT AU BA BE BG BR CA CH CL CN CO CY CZ DE DK EE EG ES EU FI FR GB GE GR HK HR HU ID IE IL IN "
         "IS IT JP KR KZ LT LU LV MA MD ME MK MT MX MY NL NO NZ PE PH PL PT QA RO RS SA SE SG SI SK TH TN TR "
         "TW UA US VN ZA").split()


def points(ranges):
    return [c for first, last in ranges for c in range(first, last + 1)]


def coverage(font, char):
    """(left, top, width, height, advance, alpha bytes); top is relative to the baseline."""
    box = font.getbbox(char, anchor="ls")
    advance = round(font.getlength(char))
    width, height = box[2] - box[0], box[3] - box[1]
    if width <= 0 or height <= 0:
        return 0, 0, 0, 0, advance, b""
    image = Image.new("L", (width, height))
    ImageDraw.Draw(image).text((-box[0], -box[1]), char, fill=255, font=font, anchor="ls")
    crop = image.getbbox()
    if crop is None:
        return 0, 0, 0, 0, advance, b""
    image = image.crop(crop)
    return box[0] + crop[0], box[1] + crop[1], image.width, image.height, advance, image.tobytes()


def nibbles(alpha):
    values = [(a * 15 + 127) // 255 for a in alpha]
    values += [0] * (len(values) % 2)
    return bytes(values[i] << 4 | values[i + 1] for i in range(0, len(values), 2))


def main(fonts, output):
    paths = [Path(fonts) / name for name in FONTS]
    has = [set(TTFont(path).getBestCmap()) for path in paths]
    basic = ImageFont.Layout.BASIC
    regular, bold, symbol = (ImageFont.truetype(str(p), SIZE, layout_engine=basic) for p in paths[:3])
    glyphs = {}
    for c in points(TEXT):
        for face, font in ((0, regular), (1, bold)):
            if c in has[face]:
                glyphs[c, face] = coverage(font, chr(c))
        if c not in has[0] and c in has[2]:
            glyphs[c, 0] = coverage(symbol, chr(c))
    for c in points(SYMBOLS):
        if c in has[2]:
            glyphs[c, 0] = coverage(symbol, chr(c))
    colour = ImageFont.truetype(str(paths[3]), 109)
    pictures = {c: chr(c) for c in points(PICTURES) if c in has[3]}
    for flag in FLAGS:
        a, b = (ord(letter) - 65 for letter in flag)
        pictures[0xF0000 + 26 * a + b] = chr(0x1F1E6 + a) + chr(0x1F1E6 + b)
    drawn = {}
    for code, text in pictures.items():
        image = Image.new("RGBA", (136, 128))
        ImageDraw.Draw(image).text((0, 0), text, font=colour, embedded_color=True)
        box = image.getbbox()
        if box is None:
            continue
        image = image.crop((0, box[1], 136, box[3]))
        scale = EMOJI / 128
        drawn[code] = image.resize((round(136 * scale), max(1, round(image.height * scale))), Image.LANCZOS)
    sheet = Image.new("RGB", (32, 32 * len(drawn)), "white")
    for row, image in enumerate(drawn.values()):
        sheet.paste(image, (0, 32 * row), image)
    palette_image = sheet.quantize(127, Image.Quantize.MAXCOVERAGE, dither=Image.Dither.NONE)
    palette = bytes(palette_image.getpalette()[:381]).ljust(381, b"\0")
    for code, image in drawn.items():
        flat = Image.new("RGB", image.size, "white")
        flat.paste(image, (0, 0), image)
        index = flat.quantize(palette=palette_image, dither=Image.Dither.NONE).tobytes()
        alpha = image.getchannel("A").tobytes()
        pixels = bytes(i + 1 if a >= 24 else 0 for i, a in zip(index, alpha))
        top = -(image.height + (EMOJI - image.height) // 2) + 6
        glyphs[code, 2] = (1, top, image.width, image.height, image.width + 2, pixels)
    ascent, descent = 30, 9
    records, data = [], []
    for (code, face), (left, top, width, height, advance, pixels) in sorted(glyphs.items()):
        records.append(struct.pack("<IBbbBBBH", code, face, left, top, width, height, min(advance, 255), 0))
        data.append(pixels if face == 2 else nibbles(pixels))
    body = b"".join([b"OWG1", struct.pack("<HHII", ascent, descent, len(records), len(palette) // 3), palette,
                     *records, *data])
    Path(output).write_bytes(zlib.compress(body, 9))
    print(len(records), "glyphs,", len(drawn), "emoji,", len(body), "bytes,", Path(output).stat().st_size, "compressed")


if __name__ == "__main__":
    main(*sys.argv[1:])
