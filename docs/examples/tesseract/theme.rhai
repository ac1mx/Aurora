// Tesseract chrome: a hairline under the title bar with a gold lead segment,
// after the gold upper frame of Tesseract's mark.

fn paint_chrome(w, h, _time, theme) {
    [
        #{ type: "line", x1: 0.0, y1: h - 0.5, x2: w, y2: h - 0.5, width: 1.0, color: theme.border },
        #{ type: "line", x1: 0.0, y1: h - 1.0, x2: 56.0, y2: h - 1.0, width: 2.0, color: theme.away },
    ]
}
