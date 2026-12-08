"""Build the Tesseract theme's text faces: Barlow plus Tesseract glyphs at Phosphor codepoints.

Aurora draws every icon as a Phosphor private-use character and searches a theme's
own fonts before Phosphor, so these faces replace each mapped icon; anything not
mapped here still falls through to Phosphor.

Glyphs follow Tesseract's `TesseractGlyph` grammar: a 24-unit canvas, 1.6-unit
strokes with bevel joins and square caps, chamfered frames. Paths taken verbatim
from Tesseract are marked `# tesseract:<kind>`.

    python -m pip install fonttools shapely
    python tools/build_tesseract_font.py <Barlow-Regular.ttf> <Barlow-SemiBold.ttf> docs/examples/tesseract/assets/fonts
"""

import re
import sys
from pathlib import Path

from fontTools.pens.ttGlyphPen import TTGlyphPen
from fontTools.ttLib import TTFont
from shapely.geometry import LinearRing, LineString, MultiPolygon, Polygon
from shapely.geometry.polygon import orient
from shapely.ops import unary_union

STROKE = 1.6
FAMILY = "Barlow Tesseract"

# Phosphor codepoint -> (path data, filled). Codepoints from crates/ui/src/icons.rs.
GLYPHS = {
    # Navigation and chrome
    0xE2C2: ("M3,11 L12,3 21,11 M5,9 L5,21 19,21 19,9 M10,21 L10,15 14,15 14,21", False),  # house
    0xE758: ("M3,4 L7,4 7,20 3,20 Z M9,4 L13,4 13,20 9,20 Z M15,5.5 L19,4.5 22.5,19 18.5,20 Z", False),  # books
    0xE470: ("M3,4 L21,4 22,9 2,9 Z M4,9 L4,21 20,21 20,9 M9,21 L9,14 15,14 15,21", False),  # store / storefront
    0xE4D6: ("M7,3 L11,3 13,5 13,9 11,11 7,11 5,9 5,5 Z M1,21 L1,17 4,14 14,14 17,17 17,21 M15,3 L18,3 20,5 20,9 18,11 16,11 M19,14 L20,14 23,17 23,21", False),  # users
    0xE68E: ("M10,2 L14,2 16,4 16,8 14,10 10,10 8,8 8,4 Z M5,21 L5,17 8,14 16,14 19,17 19,21 M4,7 L6,7 M1,21 L1,18 3,16 M20,7 L18,7 M23,21 L23,18 21,16", False),  # users three
    0xE4C2: ("M12,1 C8,1 6,4 6,8 C6,12 8,15 12,15 C16,15 18,12 18,8 C18,4 16,1 12,1 Z M7,15 C2,17 1,19 1,23 L23,23 C23,19 22,17 17,15 C15,18 9,18 7,15 Z", True),  # user  # tesseract:person
    0xE4C4: ("M12,1 C8,1 6,4 6,8 C6,12 8,15 12,15 C16,15 18,12 18,8 C18,4 16,1 12,1 Z M7,15 C2,17 1,19 1,23 L23,23 C23,19 22,17 17,15 C15,18 9,18 7,15 Z", True),  # user circle  # tesseract:person
    0xE2F0: ("M3,5 L21,5 M3,12 L21,12 M3,19 L21,19", False),  # list
    0xE270: ("M3,5 L21,5 M3,12 L21,12 M3,19 L21,19 M7,2 L7,8 M16,9 L16,15 M10,16 L10,22", False),  # gear  # tesseract:settings
    0xE432: ("M3,5 L21,5 M3,12 L21,12 M3,19 L21,19 M7,2 L7,8 M16,9 L16,15 M10,16 L10,22", False),  # sliders  # tesseract:settings
    0xE30C: ("M9,3 L15,3 19,7 19,13 15,17 9,17 5,13 5,7 Z M8,21 L16,21 M12,17 L12,21 M9,8 L15,8 M9,12 L15,12", False),  # search  # tesseract:lookup
    0xE20C: ("M12,3 L12,15 M7,10 L12,15 17,10 M3,15 L3,21 21,21 21,15", False),  # download
    0xE0CE: ("M6,17 L6,10 9,5 15,5 18,10 18,17 Z M3,17 L21,17 M10,21 L14,21 M12,2 L12,5", False),  # bell
    0xE41E: ("M1,4 L5,4 8,16 19,16 21.5,7 6,7 M9,20 L10,20 M17,20 L18,20", False),  # cart
    0xE16C: ("M5,4 L19,4 21,6 21,14 19,16 11,16 6,20 6,16 5,16 3,14 3,6 Z", False),  # chat
    0xE17C: ("M3,3 L15,3 17,5 17,11 15,13 8,13 4,16 4,13 1,10 1,5 Z M19,8 L21,8 23,10 23,16 21,18 21,21 17,18 11,18 9,16", False),  # chats
    0xE3DA: ("M12,2 L12,11 M7,5 L4,9 4,15 8,20 16,20 20,15 20,9 17,5", False),  # power
    0xE42A: ("M10,3 L3,3 3,21 10,21 M9,12 L21,12 M16,7 L21,12 16,17", False),  # sign out
    0xE396: ("M3,3 L22,12 3,21 6,12 Z M6,12 L13,12", False),  # send
    0xE5DE: ("M14,3 L21,3 21,10 M21,3 L11,13 M18,14 L18,21 3,21 3,6 10,6", False),  # external
    0xE2CE: ("M3,7 L7,3 21,3 21,17 17,21 3,21 Z M12,10 L12,16 M12,6 L12,7", False),  # info  # tesseract:info
    0xE4E0: ("M12,3 L22,21 2,21 Z M12,9 L12,14 M12,17 L12,18", False),  # warning  # tesseract:warning
    0xE3E8: ("M7,2 L17,2 22,7 22,17 17,22 7,22 2,17 2,7 Z M9,9 L10,7 14,7 15,9 12,12 12,14 M12,17 L12,18", False),  # question
    0xE19A: ("M7,2 L17,2 22,7 22,17 17,22 7,22 2,17 2,7 Z M12,6 L12,12 17,15", False),  # clock  # tesseract:clock
    0xE108: ("M3,5 L21,5 21,21 3,21 Z M7,2 L7,8 M17,2 L17,8 M3,10 L21,10 M7,14 L10,14 M14,14 L17,14 M7,18 L10,18", False),  # calendar  # tesseract:calendar
    0xE256: ("M3,7 L3,4 10,4 13,7 21,7 21,20 3,20 Z M3,10 L21,10", False),  # folder  # tesseract:folder
    0xE036: ("M20,8 L20,3 M20,8 L15,8 M20,8 L16,4 8,4 3,9 M4,16 L4,21 M4,16 L9,16 M4,16 L8,20 16,20 21,15", False),  # refresh  # tesseract:refresh
    0xE1CA: ("M8,3 L20,3 20,16 M4,7 L16,7 16,21 4,21 Z", False),  # copy  # tesseract:copy
    0xE4A6: ("M4,6 L20,6 M9,6 L9,3 15,3 15,6 M6,6 L7,21 17,21 18,6 M10,10 L10,17 M14,10 L14,17", False),  # trash  # tesseract:trash
    0xE2FA: ("M5,10 L19,10 19,21 5,21 Z M8,10 L8,6 10,3 14,3 16,6 16,10 M12,14 L12,17", False),  # lock  # tesseract:lock
    0xE308: ("M5,10 L19,10 19,21 5,21 Z M8,10 L8,6 10,3 14,3 16,6 16,10 M12,14 L12,17", False),  # lock simple  # tesseract:lock
    0xE2D6: ("M2,12 L5,9 9,9 12,12 9,15 5,15 Z M12,12 L22,12 M19,12 L19,15 M16,12 L16,14", False),  # key
    0xE150: ("M3,3 L21,3 21,21 3,21 Z M7,17 L7,11 M12,17 L12,7 M17,17 L17,13", False),  # chart bar  # tesseract:dashboard
    0xE2DE: ("M13,2 L5,13 11,13 10,22 19,10 13,10 Z", False),  # lightning  # tesseract:priority
    0xE40C: ("M4,3 L20,3 20,13 12,22 4,13 Z", False),  # shield  # tesseract:avoid frame
    0xE464: ("M3,3 L10,3 10,10 3,10 Z M14,3 L21,3 21,10 14,10 Z M3,14 L10,14 10,21 3,21 Z M14,14 L21,14 21,21 14,21 Z", False),  # grid
    0xE466: ("M12,3 L22,8 12,13 2,8 Z M2,12 L12,17 22,12 M2,16 L12,21 22,16", False),  # stack
    0xE1DA: ("M12,2 L21,7 21,17 12,22 3,17 3,7 Z M3,7 L12,12 21,7 M12,12 L12,22", False),  # cube
    0xE390: ("M12,2 L21,7 21,17 12,22 3,17 3,7 Z M3,7 L12,12 21,7 M12,12 L12,22 M7.5,4.5 L16.5,9.5", False),  # package
    0xE26E: ("M6,7 L18,7 22,11 22,18 19,18 16,15 8,15 5,18 2,18 2,11 Z M7,9.5 L7,12.5 M5.5,11 L8.5,11 M16,10 L16,10.6 M18,12 L18,12.6", False),  # controller
    0xE32E: ("M2,4 L22,4 22,17 2,17 Z M12,17 L12,21 M7,21 L17,21", False),  # monitor
    0xE560: ("M2,4 L22,4 22,17 2,17 Z M12,17 L12,21 M7,21 L17,21", False),  # desktop
    0xE2A0: ("M3,6 L21,6 21,18 3,18 Z M3,12 L21,12 M16,9 L17,9 M16,15 L17,15", False),  # drives
    0xE288: ("M7,2 L17,2 22,7 22,17 17,22 7,22 2,17 2,7 Z M2,12 L22,12 M12,2 L8,7 8,17 12,22 M12,2 L16,7 16,17 12,22", False),  # globe
    0xE478: ("M3,3 L12,3 21,12 12,21 3,12 Z M7.5,7.5 L8.5,7.5", False),  # tag
    0xE266: ("M3,4 L21,4 14,12 14,20 10,18 10,12 Z", False),  # funnel
    0xE444: ("M7,3 L7,21 M3,17 L7,21 11,17 M17,21 L17,3 M13,7 L17,3 21,7", False),  # sort
    0xE220: ("M2,12 L7,6 17,6 22,12 17,18 7,18 Z M10,10 L14,10 14,14 10,14 Z", False),  # eye
    0xE224: ("M2,12 L7,6 17,6 22,12 17,18 7,18 Z M10,10 L14,10 14,14 10,14 Z M3,3 L21,21", False),  # eye slash
    0xE348: ("M5,3 L15,3 19,7 19,21 5,21 Z M15,3 L15,7 19,7 M8,12 L16,12 M8,16 L14,16", False),  # note
    0xE46A: ("M12,2 L15,9 22,9 16.5,13.5 18.5,21 12,16.5 5.5,21 7.5,13.5 2,9 9,9 Z", False),  # star
    0xE67E: ("M7,3 L17,3 17,10 14,13 10,13 7,10 Z M7,5 L3,5 3,8 7,11 M17,5 L21,5 21,8 17,11 M12,13 L12,18 M8,21 L16,21 16,18 8,18 Z", False),  # trophy
    0xE242: ("M12,1.5 C12.8,5 16.5,7 18,10.5 C18.4,9.2 18.3,8 17.8,6.8 C20,8.8 20.5,12.5 19.5,15.5 C18.3,19.3 15.3,21.6 12,21.6 C8,21.6 4.6,18.6 4.6,14.4 C4.6,11.2 6.4,8.8 8.3,7.4 C8.1,9.3 8.7,10.9 9.8,11.8 C9.4,8 10.3,4.4 12,1.5 Z M12,13.5 C13.6,15 14.6,16.4 14.3,18.3 C14,19.7 13.1,20.3 12,20.3 C10.8,20.3 9.7,19.5 9.7,18 C9.7,16.4 10.7,15 12,13.5 Z", True),  # fire  # tesseract:medal-damage
    0xE10E: ("M2,7 L7,7 9,4 15,4 17,7 22,7 22,20 2,20 Z M10,10 L14,10 16,12 16,15 14,17 10,17 8,15 8,12 Z", False),  # camera
    0xE44A: ("M3,9 L7,9 12,4 12,20 7,15 3,15 Z M15,9 L17,12 15,15 M18,6 L21,12 18,18", False),  # speaker high
    0xE45C: ("M3,9 L7,9 12,4 12,20 7,15 3,15 Z M15,9 L21,15 M21,9 L15,15", False),  # speaker x
    0xE1FE: ("M4,12 L6,12 M11,12 L13,12 M18,12 L20,12", False),  # dots
    # Controls
    0xE4F6: ("M6,6 L18,18 M18,6 L6,18", False),  # x  # tesseract:close
    0xE3D4: ("M5,12 L19,12 M12,5 L12,19", False),  # plus  # tesseract:plus
    0xE32A: ("M5,12 L19,12", False),  # minus  # tesseract:minus
    0xE182: ("M4,12 L9,17 20,5", False),  # check  # tesseract:check
    0xE136: ("M5,8 L12,15 19,8", False),  # caret down  # tesseract:down
    0xE13C: ("M5,16 L12,9 19,16", False),  # caret up  # tesseract:up
    0xE13A: ("M8,5 L15,12 8,19", False),  # caret right  # tesseract:next
    0xE138: ("M16,5 L9,12 16,19", False),  # caret left / back  # tesseract:next mirrored
    0xE058: ("M14,5 L7,12 14,19 M7,12 L21,12", False),  # arrow left  # tesseract:back
    0xE06C: ("M10,5 L17,12 10,19 M17,12 L3,12", False),  # arrow right  # tesseract:back mirrored
    0xE45E: ("M5,5 L19,5 19,19 5,19 Z", False),  # square / maximize
    0xE1CC: ("M8,4 L20,4 20,16 M4,8 L16,8 16,20 4,20 Z", False),  # restore  # tesseract:restore
    0xE46C: ("M6,6 L18,6 18,18 6,18 Z", False),  # stop
    0xE3D0: ("M6,4 L19,12 6,20 Z", False),  # play
}

# Tesseract's 24-unit canvas maps onto Phosphor's 256-unit grid (glyph x = 4g,
# y = 960 - 4g in a 1024 em); scaled again into Barlow's 1000 em.
EM_SCALE = 1000 / 1024


def tokens(data):
    return re.findall(r"[MLCZF]|-?\d*\.?\d+", data)


def subpaths(data):
    """Yield (points, closed) per subpath, with cubic curves flattened."""
    toks = tokens(data)
    i, cmd, pts, out, cur = 0, None, [], [], (0.0, 0.0)

    def num():
        nonlocal i
        v = float(toks[i]); i += 1
        return v

    while i < len(toks):
        t = toks[i]
        if t == "F":
            i += 2  # fill-rule prefix "F1"
            continue
        if t in "MLCZ":
            cmd = t; i += 1
            if t == "Z":
                if pts: out.append((pts, True))
                pts = []
                continue
            if t == "M":
                if pts: out.append((pts, False))
                cur = (num(), num()); pts = [cur]; cmd = "L"
                continue
        if cmd == "L":
            cur = (num(), num()); pts.append(cur)
        elif cmd == "C":
            c1, c2, end = (num(), num()), (num(), num()), (num(), num())
            p0 = cur
            for k in range(1, 17):
                s = k / 16
                x = (1-s)**3*p0[0] + 3*(1-s)**2*s*c1[0] + 3*(1-s)*s**2*c2[0] + s**3*end[0]
                y = (1-s)**3*p0[1] + 3*(1-s)**2*s*c1[1] + 3*(1-s)*s**2*c2[1] + s**3*end[1]
                pts.append((x, y))
            cur = end
    if pts: out.append((pts, False))
    return out


def outline(data, filled):
    shapes = None
    for pts, closed in subpaths(data):
        if filled:
            shape = Polygon(pts).buffer(0)
            shapes = shape if shapes is None else shapes.symmetric_difference(shape)
        else:
            if len(pts) < 2: continue
            line = LinearRing(pts) if closed and len(pts) >= 3 else LineString(pts)
            shape = line.buffer(STROKE / 2, cap_style="square", join_style="bevel")
            shapes = shape if shapes is None else unary_union([shapes, shape])
    return shapes


def to_font(x, y):
    return round(x * 256 / 24 * 4 * EM_SCALE), round((960 - y * 256 / 24 * 4) * EM_SCALE)


def draw(geometry, glyph_set):
    pen = TTGlyphPen(glyph_set)
    polys = geometry.geoms if isinstance(geometry, MultiPolygon) else [geometry]
    for poly in polys:
        poly = Polygon([to_font(*p) for p in poly.exterior.coords], [[to_font(*p) for p in r.coords] for r in poly.interiors])
        poly = orient(poly.buffer(0), sign=-1.0)  # TrueType: outer clockwise, holes counter-clockwise
        for ring in [poly.exterior, *poly.interiors]:
            coords = list(ring.coords)[:-1]
            pen.moveTo(coords[0])
            for p in coords[1:]: pen.lineTo(p)
            pen.closePath()
    return pen.glyph()


def build(source, target, style):
    font = TTFont(source)
    order = font.getGlyphOrder()
    glyf, hmtx = font["glyf"], font["hmtx"]
    for cp, (data, filled) in GLYPHS.items():
        name = f"uni{cp:04X}"
        glyph = draw(outline(data, filled), font.getGlyphSet())
        if name not in order: order.append(name)
        glyf[name] = glyph
        glyph.recalcBounds(glyf)
        hmtx[name] = (1000, glyph.xMin if glyph.numberOfContours else 0)
        for table in font["cmap"].tables:
            if table.isUnicode(): table.cmap[cp] = name
    font.setGlyphOrder(order)
    names = font["name"]
    full = f"{FAMILY} {style}" if style != "Regular" else FAMILY
    for rec in list(names.names):
        if rec.nameID in (1, 16): rec.string = FAMILY
        elif rec.nameID == 4: rec.string = f"{FAMILY} {style}"
        elif rec.nameID == 6: rec.string = f"{FAMILY.replace(' ', '')}-{style}"
        elif rec.nameID == 3: rec.string = f"{FAMILY.replace(' ', '')}-{style};Aurora"
    font.save(target)
    print(f"{target}: {len(GLYPHS)} glyphs ({full})")


if __name__ == "__main__":
    regular, semibold, out = sys.argv[1:4]
    out = Path(out); out.mkdir(parents=True, exist_ok=True)
    build(regular, out / "BarlowTesseract-Regular.ttf", "Regular")
    build(semibold, out / "BarlowTesseract-SemiBold.ttf", "SemiBold")
