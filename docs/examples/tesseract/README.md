# Tesseract

Aurora in the visual language of Tesseract's native apps.

- **Colour:** Tesseract's "classic" charcoal (`#16181B` canvas, `#202327` panes), ice-blue accent
  `#8FC7DF`, dusty-red danger `#E3A7AD`, gold `#D6BD8A` for away and the title-bar lead line, and a deep
  gold Play button `#8C6D17` (Aurora always draws a white label on Play).
- **Geometry:** square corners, 1px hairlines, tinted selection instead of solid fills, 40px title bar.
- **Glyphs:** Tesseract's 24-unit vector glyphs (1.6 strokes, bevel joins, square caps, chamfered
  frames), carried in the theme fonts at Phosphor's codepoints. Icons without a Tesseract drawing keep
  Phosphor.
- **Options:** Accent (Ice Blue, Gold, Dusty Red) and Edge Radius.

## Fonts

`assets/fonts/BarlowTesseract-*.ttf` are Barlow (SIL Open Font License 1.1, see `assets/fonts/OFL.txt`)
with the glyphs added. Rebuild them with `tools/build_tesseract_font.py` in the Aurora repository.
