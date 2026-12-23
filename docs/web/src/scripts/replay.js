// Recorded smelt sessions (docs/shots), replayed as text in the `[data-replay]` figures given to
// `smeltReplay.mount`.
(function () {
  // The dark terminal palette, as the README GIF draws it (docs/shots/src/render.ts).
  var BASE16 = [
    "#000000", "#ef6b5b", "#8fbf6a", "#e6b450", "#6aa4e0", "#c586c0", "#56c2b0", "#e8dfd6",
    "#7d7268", "#ff8577", "#a8d98a", "#f5ca6e", "#8abaf2", "#dba1d6", "#7ad9c6", "#ffffff",
  ];
  // Its light counterpart, for terminals that ask for the light scheme with
  // `--term-scheme: light`. Other colors get their lightness flipped.
  var LIGHT16 = [
    "#3a2f27", "#c8372d", "#3f7d20", "#a86b00", "#1f5fae", "#9b3fa0", "#1b7f72", "#6b5348",
    "#8a7a6e", "#d9483d", "#4f9a2c", "#bf7d00", "#2f73c9", "#b256b8", "#2a9a8b", "#3a2f27",
  ];
  var ANSI16 = [
    [0, 0, 0], [205, 0, 0], [0, 205, 0], [205, 205, 0], [0, 0, 238], [205, 0, 205], [0, 205, 205], [229, 229, 229],
    [127, 127, 127], [255, 0, 0], [0, 255, 0], [255, 255, 0], [92, 92, 255], [255, 0, 255], [0, 255, 255], [255, 255, 255],
  ];
  var CUBE = [0, 95, 135, 175, 215, 255];
  var FG = "var(--term-fg)";
  var BG = "var(--term-bg)";
  var reducedMotion = window.matchMedia("(prefers-reduced-motion: reduce)").matches;

  function xtermRgb(n) {
    if (n < 16) return ANSI16[n];
    if (n >= 232) {
      var g = 8 + (n - 232) * 10;
      return [g, g, g];
    }
    n -= 16;
    return [CUBE[Math.floor(n / 36)], CUBE[Math.floor(n / 6) % 6], CUBE[n % 6]];
  }

  function rgb(c) {
    return "rgb(" + c[0] + "," + c[1] + "," + c[2] + ")";
  }

  // The same hue and saturation with the lightness mirrored.
  function flip(c) {
    var r = c[0] / 255, g = c[1] / 255, b = c[2] / 255;
    var max = Math.max(r, g, b), min = Math.min(r, g, b);
    var l = (max + min) / 2, d = max - min;
    var s = d === 0 ? 0 : d / (1 - Math.abs(2 * l - 1));
    var h = d === 0 ? 0 : max === r ? ((g - b) / d + 6) % 6 : max === g ? (b - r) / d + 2 : (r - g) / d + 4;
    var l2 = 1 - l;
    var a = s * Math.min(l2, 1 - l2);
    function f(n) {
      var k = (n + 2 * h) % 12;
      return Math.round(255 * (l2 - a * Math.max(-1, Math.min(k - 3, 9 - k, 1))));
    }
    return [f(0), f(8), f(4)];
  }

  function xterm256(n, light, flipped) {
    if (flipped) return rgb(flip(xtermRgb(n)));
    return n < 16 ? (light ? LIGHT16 : BASE16)[n] : rgb(xtermRgb(n));
  }

  // A CSS color as [r, g, b]: #rgb, #rrggbb or rgb().
  function parseColor(css) {
    if (css[0] !== "#") return css.match(/\d+/g).slice(0, 3).map(Number);
    var hex = css.length === 4 ? css.replace(/[0-9a-f]/gi, "$&$&").slice(1) : css.slice(1);
    return [0, 2, 4].map(function (i) { return parseInt(hex.slice(i, i + 2), 16); });
  }

  function luminance(c) {
    var l = c.map(function (v) {
      v /= 255;
      return v <= 0.03928 ? v / 12.92 : Math.pow((v + 0.055) / 1.055, 2.4);
    });
    return 0.2126 * l[0] + 0.7152 * l[1] + 0.0722 * l[2];
  }

  // Text in the color it was recorded in, unless that is too faint to read on its background:
  // then darkened (on a light surface) or lightened (on a dark one) in the same hue until it
  // reads at 4.5:1, so dim and muted text stay quieter than the rest but stay legible.
  var readableCache = {};
  function readable(fg, bg, dim) {
    var key = fg + " " + bg + " " + dim;
    if (readableCache[key]) return readableCache[key];
    var f = parseColor(fg), b = parseColor(bg);
    if (dim) f = f.map(function (v, i) { return (v + b[i]) / 2; });
    var lb = luminance(b);
    var toward = lb >= 0.4 ? 0 : 255;
    var out = f;
    for (var t = 0; t <= 1; t += 0.02) {
      out = f.map(function (v) { return Math.round(v + (toward - v) * t); });
      var lf = luminance(out);
      if ((Math.max(lf, lb) + 0.05) / (Math.min(lf, lb) + 0.05) >= 4.5) break;
    }
    return (readableCache[key] = rgb(out));
  }

  // Applies one SGR sequence to the pen. Recordings use only reset, bold, dim,
  // italic, reverse, and default, 256-color or truecolor foreground and background.
  // `flipped` mirrors the lightness of a dark recording shown in the light scheme.
  // A vivid color (a bubble, a tile, a snake) is an accent, not a surface: flipped, it keeps its
  // own color, and so does text on a vivid background, so white on blue stays white on blue.
  // `fill` is the foreground a block element paints with, which follows its own vividness.
  function sgr(pen, params, light, flipped) {
    var base = light ? LIGHT16 : BASE16;
    var p = params === "" ? [0] : params.split(";").map(Number);
    for (var i = 0; i < p.length; i++) {
      var c = p[i];
      if (c === 0) (pen.fgs = pen.bgs = null), (pen.bold = pen.dim = pen.italic = pen.reverse = false);
      else if (c === 1) pen.bold = true;
      else if (c === 2) pen.dim = true;
      else if (c === 3) pen.italic = true;
      else if (c === 22) pen.bold = pen.dim = false;
      else if (c === 23) pen.italic = false;
      else if (c === 7) pen.reverse = true;
      else if (c === 27) pen.reverse = false;
      else if (c === 39) pen.fgs = null;
      else if (c === 49) pen.bgs = null;
      else if (c >= 30 && c <= 37) pen.fgs = [base[c - 30]];
      else if (c >= 90 && c <= 97) pen.fgs = [base[c - 82]];
      else if (c >= 40 && c <= 47) pen.bgs = [base[c - 40]];
      else if (c >= 100 && c <= 107) pen.bgs = [base[c - 92]];
      else if (c === 38 || c === 48) {
        var colors;
        if (p[i + 1] === 5) {
          var x = xtermRgb(p[i + 2]);
          colors = [xterm256(p[i + 2], light, flipped), xterm256(p[i + 2], false, false), vivid(x)];
          i += 2;
        } else if (p[i + 1] === 2) {
          var tc = [p[i + 2], p[i + 3], p[i + 4]];
          colors = [rgb(flipped ? flip(tc) : tc), rgb(tc), vivid(tc)];
          i += 4;
        }
        if (c === 38) pen.fgs = colors;
        else pen.bgs = colors;
      }
    }
    var own = function (c) { return c[flipped && c[2] ? 1 : 0]; };
    pen.bg = pen.bgs ? own(pen.bgs) : null;
    pen.fill = pen.fgs ? own(pen.fgs) : null;
    pen.fg = pen.fgs ? pen.fgs[flipped && pen.bgs && pen.bgs[2] && pen.fgs[1] ? 1 : 0] : null;
    if (pen.reverse) {
      // The text color becomes the background and the background the text color. Text on a
      // vivid background keeps the dark recording's color, so black on orange stays black.
      var vividBg = pen.fgs && pen.fgs[2] && flipped;
      pen.bg = pen.fgs ? own(pen.fgs) : FG;
      pen.fg = pen.bgs ? pen.bgs[vividBg ? 1 : 0] : vividBg ? BASE16[0] : BG;
      pen.fill = pen.fg;
    }
  }

  // Whether a color is saturated and far from gray.
  function vivid(c) {
    return Math.max(c[0], c[1], c[2]) - Math.min(c[0], c[1], c[2]) >= 100;
  }

  // Characters a terminal gives two cells (East Asian Wide, emoji presentation).
  var WIDE = [
    [0x1100, 0x115f], [0x231a, 0x231b], [0x23e9, 0x23ec], [0x23f0, 0x23f0], [0x23f3, 0x23f3],
    [0x25fd, 0x25fe], [0x2614, 0x2615], [0x2648, 0x2653], [0x267f, 0x267f], [0x2693, 0x2693],
    [0x26a1, 0x26a1], [0x26aa, 0x26ab], [0x26bd, 0x26be], [0x26c4, 0x26c5], [0x26ce, 0x26ce],
    [0x26d4, 0x26d4], [0x26ea, 0x26ea], [0x26f2, 0x26f3], [0x26f5, 0x26f5], [0x26fa, 0x26fa],
    [0x26fd, 0x26fd], [0x2705, 0x2705], [0x270a, 0x270b], [0x2728, 0x2728], [0x274c, 0x274c],
    [0x274e, 0x274e], [0x2753, 0x2755], [0x2757, 0x2757], [0x2795, 0x2797], [0x27b0, 0x27b0],
    [0x27bf, 0x27bf], [0x2b1b, 0x2b1c], [0x2b50, 0x2b50], [0x2b55, 0x2b55], [0x2e80, 0xa4cf],
    [0xac00, 0xd7a3], [0xf900, 0xfaff], [0xfe30, 0xfe4f], [0xff00, 0xff60], [0xffe0, 0xffe6],
    [0x1f300, 0x1f64f], [0x1f900, 0x1f9ff],
  ];
  // Nerd Font icons: the symbols font draws them one em wide, so they are sized to the cell.
  function isIcon(cp) {
    return (cp >= 0xe000 && cp <= 0xf8ff) || cp >= 0xf0000;
  }
  function cellWidth(cp) {
    for (var i = 0; i < WIDE.length; i++) if (cp >= WIDE[i][0] && cp <= WIDE[i][1]) return 2;
    return 1;
  }

  // Box-drawing arms (left, right, up, down), painted to the cell edges so lines
  // join across cells whatever the font does.
  var BOX = {
    0x2500: "lr", 0x2502: "ud", 0x250c: "rd", 0x2510: "ld", 0x2514: "ur", 0x2518: "ul",
    0x251c: "udr", 0x2524: "udl", 0x252c: "lrd", 0x2534: "lru", 0x253c: "lrud",
    0x256d: "rd", 0x256e: "ld", 0x2570: "ur", 0x256f: "ul",
  };
  var ARM = {
    l: "0 50% / calc(50% + var(--stroke) / 2) var(--stroke)",
    r: "100% 50% / calc(50% + var(--stroke) / 2) var(--stroke)",
    u: "50% 0 / var(--stroke) calc(50% + var(--stroke) / 2)",
    d: "50% 100% / var(--stroke) calc(50% + var(--stroke) / 2)",
  };
  function boxBackground(arms, fg, bg) {
    var layers = arms.split("").map(function (a) {
      return "linear-gradient(" + fg + "," + fg + ") " + ARM[a] + " no-repeat";
    });
    return layers.join(",") + "," + (bg || "transparent");
  }

  // Where each of a braille pattern's eight dots sits in its cell, by bit.
  var BRAILLE = ["0 0", "0 33.33%", "0 66.67%", "100% 0", "100% 33.33%", "100% 66.67%", "0 100%", "100% 100%"];

  // Block elements painted as backgrounds, split on whole pixels so stacked
  // half blocks (the logo) tile without seams.
  function blockBackground(cp, fg, bg) {
    if (cp === 0x2580) return "linear-gradient(" + fg + " var(--half)," + bg + " var(--half))";
    if (cp === 0x2584) return "linear-gradient(" + bg + " var(--half)," + fg + " var(--half))";
    if (cp === 0x2588) return fg;
    // Bars that end within a cell, by eighths.
    if (cp >= 0x2589 && cp <= 0x258f) {
      var part = (0x2590 - cp) * 12.5 + "%";
      return "linear-gradient(to right," + fg + " " + part + "," + bg + " " + part + ")";
    }
    if (cp === 0x2590) return "linear-gradient(to right," + bg + " 50%," + fg + " 50%)";
    // Braille patterns as round dots, whether or not the font carries them.
    if (cp > 0x2800 && cp <= 0x28ff) {
      var dots = [];
      for (var b = 0; b < 8; b++) {
        if ((cp - 0x2800) & (1 << b)) {
          dots.push("radial-gradient(circle closest-side," + fg + " 50%,transparent 75%) " + BRAILLE[b] + " / 50% 25% no-repeat");
        }
      }
      return dots.join(",") + "," + bg;
    }
    // Powerline arrows, as two half-cell diagonals meeting at the tip.
    if (cp === 0xe0b0 || cp === 0xe0b2) {
      var side = cp === 0xe0b0 ? "right" : "left";
      return (
        "linear-gradient(to top " + side + "," + fg + " 50%," + bg + " 50%) 0 0 / 100% var(--half) no-repeat," +
        "linear-gradient(to bottom " + side + "," + fg + " 50%," + bg + " 50%) 0 100% / 100% calc(100% - var(--half)) no-repeat"
      );
    }
    // Powerline round caps, as a half ellipse against the flat side.
    if (cp === 0xe0b4 || cp === 0xe0b6) {
      var flat = cp === 0xe0b4 ? "0" : "100%";
      return "radial-gradient(ellipse 100% 50% at " + flat + " 50%," + fg + " 97%," + bg + " 100%)";
    }
    return null;
  }

  // Kitty graphics Unicode placeholders: U+10EEEE cells whose foreground is the
  // image id, with combining marks for the image row and column they show.
  var PLACEHOLDER = 0x10eeee;
  var MARKS = [
    0x305, 0x30d, 0x30e, 0x310, 0x312, 0x33d, 0x33e, 0x33f, 0x346, 0x34a, 0x34b, 0x34c, 0x350,
    0x351, 0x352, 0x357, 0x35b, 0x363, 0x364, 0x365, 0x366, 0x367, 0x368, 0x369, 0x36a, 0x36b,
    0x36c, 0x36d, 0x36e, 0x36f, 0x483, 0x484, 0x485, 0x486, 0x487, 0x592, 0x593, 0x594, 0x595,
    0x597, 0x598, 0x599, 0x59c, 0x59d, 0x59e, 0x59f, 0x5a0, 0x5a1, 0x5a8, 0x5a9, 0x5ab, 0x5ac,
    0x5af, 0x5c4, 0x610, 0x611, 0x612, 0x613, 0x614, 0x615, 0x616, 0x617, 0x657, 0x658, 0x659,
    0x65a, 0x65b, 0x65d, 0x65e, 0x6d6, 0x6d7, 0x6d8, 0x6d9, 0x6da, 0x6db, 0x6dc, 0x6df, 0x6e0,
    0x6e1, 0x6e2, 0x6e4, 0x6e7, 0x6e8, 0x6eb, 0x6ec, 0x730, 0x732, 0x733, 0x735, 0x736, 0x73a,
    0x73d, 0x73f, 0x740, 0x741, 0x743, 0x745, 0x747, 0x749, 0x74a, 0x7eb, 0x7ec, 0x7ed, 0x7ee,
    0x7ef, 0x7f0, 0x7f1, 0x7f3, 0x816, 0x817, 0x818, 0x819, 0x81b, 0x81c, 0x81d, 0x81e, 0x81f,
    0x820, 0x821, 0x822, 0x823, 0x825, 0x826, 0x827, 0x829, 0x82a, 0x82b, 0x82c, 0x82d, 0x951,
    0x953, 0x954, 0xf82, 0xf83, 0xf86, 0xf87, 0x135d, 0x135e, 0x135f, 0x17dd, 0x193a, 0x1a17,
    0x1a75, 0x1a76, 0x1a77, 0x1a78, 0x1a79, 0x1a7a, 0x1a7b, 0x1a7c, 0x1b6b, 0x1b6d, 0x1b6e, 0x1b6f,
    0x1b70, 0x1b71, 0x1b72, 0x1b73, 0x1cd0, 0x1cd1, 0x1cd2, 0x1cda, 0x1cdb, 0x1ce0, 0x1dc0, 0x1dc1,
    0x1dc3, 0x1dc4, 0x1dc5, 0x1dc6, 0x1dc7, 0x1dc8, 0x1dc9, 0x1dcb, 0x1dcc, 0x1dd1, 0x1dd2, 0x1dd3,
    0x1dd4, 0x1dd5, 0x1dd6, 0x1dd7, 0x1dd8, 0x1dd9, 0x1dda, 0x1ddb, 0x1ddc, 0x1ddd, 0x1dde, 0x1ddf,
    0x1de0, 0x1de1, 0x1de2, 0x1de3, 0x1de4, 0x1de5, 0x1de6, 0x1dfe, 0x20d0, 0x20d1, 0x20d4, 0x20d5,
    0x20d6, 0x20d7, 0x20db, 0x20dc, 0x20e1, 0x20e7, 0x20e9, 0x20f0, 0x2cef, 0x2cf0, 0x2cf1, 0x2de0,
    0x2de1, 0x2de2, 0x2de3, 0x2de4, 0x2de5, 0x2de6, 0x2de7, 0x2de8, 0x2de9, 0x2dea, 0x2deb, 0x2dec,
    0x2ded, 0x2dee, 0x2def, 0x2df0, 0x2df1, 0x2df2, 0x2df3, 0x2df4, 0x2df5, 0x2df6, 0x2df7, 0x2df8,
    0x2df9, 0x2dfa, 0x2dfb, 0x2dfc, 0x2dfd, 0x2dfe, 0x2dff, 0xa66f, 0xa67c, 0xa67d, 0xa6f0, 0xa6f1,
    0xa8e0, 0xa8e1, 0xa8e2, 0xa8e3, 0xa8e4, 0xa8e5, 0xa8e6, 0xa8e7, 0xa8e8, 0xa8e9, 0xa8ea, 0xa8eb,
    0xa8ec, 0xa8ed, 0xa8ee, 0xa8ef, 0xa8f0, 0xa8f1, 0xaab0, 0xaab2, 0xaab3, 0xaab7, 0xaab8, 0xaabe,
    0xaabf, 0xaac1, 0xfe20, 0xfe21, 0xfe22, 0xfe23, 0xfe24, 0xfe25, 0xfe26, 0x10a0f, 0x10a38,
    0x1d185, 0x1d186, 0x1d187, 0x1d188, 0x1d189, 0x1d1aa, 0x1d1ab, 0x1d1ac, 0x1d1ad, 0x1d242,
    0x1d243, 0x1d244,
  ];
  function imageBackground(image, row, col, flipped) {
    return (
      "background:url(" + image.url + ") calc(" + -col + " * var(--cell)) calc(" + -row + " * var(--row)) / " +
      "calc(" + image.cols + " * var(--cell)) calc(" + image.rows + " * var(--row)) no-repeat;" +
      (flipped && !image.photo ? "filter:invert(1) hue-rotate(180deg);" : "")
    );
  }

  // `ink` is the terminal's own text and background colors.
  function styleOf(pen, ink) {
    var fg = pen.fg || FG;
    var bg = pen.bg || BG;
    var css = "color:" + readable(fg === FG ? ink.fg : fg === BG ? ink.bg : fg, bg === FG ? ink.fg : bg === BG ? ink.bg : bg, pen.dim) + ";";
    if (pen.bg) css += "background:" + pen.bg + ";";
    if (pen.bold) css += "font-weight:700;";
    if (pen.italic) css += "font-style:italic;";
    return css;
  }

  function renderLine(line, light, flipped, images, ink) {
    var row = document.createElement("div");
    var pen = { fg: null, bg: null, fill: null, fgs: null, bgs: null, bold: false, dim: false, italic: false, reverse: false };
    var run = "";
    var runStyle = "";
    // Every span is sized in whole cells, so columns line up across rows
    // whatever the font's advance rounds to.
    function span(text, cells, css, cls) {
      var s = document.createElement("span");
      s.textContent = text;
      s.style.cssText = (css || "") + "width:calc(" + cells + " * var(--cell));";
      if (cls) s.className = cls;
      row.appendChild(s);
    }
    function flush() {
      if (run) span(run, run.length, runStyle);
      run = "";
    }
    // A run of horizontal rules is one span with one stroke, so it never
    // breaks up into dashes at cell edges.
    var rule = 0;
    var ruleStyle = "";
    var ruleFg = "";
    function flushRule() {
      if (!rule) return;
      var css = ruleStyle + "background:linear-gradient(" + ruleFg + "," + ruleFg + ") 0 50% / 100% var(--stroke) no-repeat;";
      span("\u2500".repeat(rule), rule, css, "x");
      rule = 0;
    }
    // The run of placeholder cells being drawn: its image, row, first column and length.
    var place = null;
    function flushPlace() {
      if (!place) return;
      var image = images && images[place.id];
      var css = image ? imageBackground(image, place.row, place.col, flipped) : "";
      span("", place.cells, css);
      place = null;
    }
    // Cells drawn since the background last changed.
    var bgCells = 0;
    var parts = line.split(/\x1b\[([0-9;]*)m/);
    for (var i = 0; i < parts.length; i++) {
      if (i % 2) {
        var prevBg = pen.bg;
        var id = parts[i].match(/^38;2;(\d+);(\d+);(\d+)$/);
        pen.image = id ? (+id[1] << 16) | (+id[2] << 8) | +id[3] : pen.image;
        sgr(pen, parts[i], light, flipped);
        if (pen.bg !== prevBg) bgCells = 0;
        continue;
      }
      if (!parts[i]) continue;
      var css = styleOf(pen, ink);
      var chars = Array.from(parts[i]);
      for (var c = 0; c < chars.length; c++) {
        var ch = chars[c];
        var cp = ch.codePointAt(0);
        if (cp === PLACEHOLDER) {
          flushRule();
          flush();
          var marks = [];
          while (c + 1 < chars.length && MARKS.indexOf(chars[c + 1].codePointAt(0)) >= 0) {
            marks.push(MARKS.indexOf(chars[++c].codePointAt(0)));
          }
          if (place && (marks.length || place.id !== pen.image)) flushPlace();
          if (!place) place = { id: pen.image, row: marks[0] || 0, col: marks[1] || 0, cells: 0 };
          place.cells++;
          bgCells++;
          continue;
        }
        flushPlace();
        bgCells++;
        if (cp === 0x2500 && !pen.bg) {
          var fg0 = pen.dim ? "color-mix(in srgb," + (pen.fg || FG) + " 50%," + BG + ")" : pen.fg || FG;
          if (rule && (css !== ruleStyle || fg0 !== ruleFg)) flushRule();
          flush();
          ruleStyle = css;
          ruleFg = fg0;
          rule++;
          continue;
        }
        flushRule();
        if (cp <= 0x7e) {
          if (css !== runStyle) flush();
          runStyle = css;
          run += ch;
          continue;
        }
        // Every other character gets its own cell, so a fallback glyph with
        // a different advance cannot shift the columns after it.
        flush();
        var fg = pen.dim ? "color-mix(in srgb," + (pen.fg || FG) + " 50%," + (pen.bg || BG) + ")" : pen.fg || FG;
        var fill = pen.dim ? "color-mix(in srgb," + (pen.fill || FG) + " 50%," + (pen.bg || BG) + ")" : pen.fill || FG;
        var block = blockBackground(cp, fill, pen.bg || BG);
        if (block) span(ch, 1, css + "background:" + block + ";", "c x");
        else if (BOX[cp]) span(ch, 1, css + "background:" + boxBackground(BOX[cp], fg, pen.bg) + ";", "c x");
        else span(ch, cellWidth(cp), css, isIcon(cp) ? "c n" : "c");
      }
    }
    flushPlace();
    flushRule();
    flush();
    // A background switched on with no cells after it is what tmux records for
    // a line erased in that color: run it to the right edge, as the terminal
    // drew it. Drawn cells, the cursor among them, are always recorded.
    if (pen.bg && bgCells === 0) {
      var rest = document.createElement("span");
      rest.style.cssText = "background:" + pen.bg + ";width:100%;";
      row.appendChild(rest);
    }
    return row;
  }

  // How close the camera gets, and how much of its view it keeps between the cursor and the edge.
  var ZOOM = 1.6;
  var MARGIN = 0.3;

  function Replay(el) {
    this.el = el;
    this.screen = el.querySelector(".term__screen");
    // The terminal window, which shrinks inside the figure when a recording resizes it.
    this.window = document.createElement("div");
    this.window.className = "term__window";
    this.screen.replaceWith(this.window);
    // What the camera moves: the screen, and the pointer over it.
    this.scene = document.createElement("div");
    this.scene.className = "term__scene";
    this.scene.appendChild(this.screen);
    this.window.appendChild(this.scene);
    // Keys pressed in the frame, shown like a key-capture app below the window.
    this.keys = document.createElement("div");
    this.keys.className = "term__keys";
    this.keys.setAttribute("aria-hidden", "true");
    this.el.appendChild(this.keys);
    // The mouse pointer, for a recording that moves it.
    this.pointer = document.createElementNS("http://www.w3.org/2000/svg", "svg");
    this.pointer.setAttribute("class", "term__pointer");
    this.pointer.setAttribute("viewBox", "0 0 12 19");
    this.pointer.setAttribute("aria-hidden", "true");
    this.pointer.innerHTML =
      '<path d="M1 1v15l3.6-3.4 2.6 5.9 2.4-1-2.6-5.8H12z" fill="#111" stroke="#fff" stroke-width="1.2" stroke-linejoin="round"/>';
    this.pointer.setAttribute("hidden", "");
    this.scene.appendChild(this.pointer);
    this.at = null;
    // Where the camera looks: the left and top edge of its view, in pixels of the zoomed screen.
    this.view = [0, 0];
    this.frames = null;
    this.index = 0;
    this.timer = null;
    this.playing = false;
    // Counts the times it was paused, so what was planned before does not go on.
    this.turn = 0;
    this.visible = false;
  }

  // `low` fetches without competing with what the page needs now.
  Replay.prototype.load = function (low) {
    if (this.loading) return this.loading;
    var self = this;
    var cancel = (this.cancel = new AbortController());
    // A page that already holds the recording passes it as `el.__data`.
    var source = this.el.__data
      ? Promise.resolve(this.el.__data)
      : fetch(this.el.dataset.replay, { signal: AbortSignal.any([cancel.signal, AbortSignal.timeout(15000)]), priority: low ? "low" : "auto" }).then(function (r) {
          if (!r.ok) throw new Error("HTTP " + r.status);
          return r.json();
        });
    var loading = source
      .then(function (data) {
        if (self.loading !== loading) return false;
        if (!data || !(data.cols > 0) || !(data.rows > 0) || !Array.isArray(data.frames) || !data.frames.length) {
          throw new Error("Invalid recording");
        }
        self.cols = data.cols;
        self.rows = data.rows;
        self.frames = data.frames;
        self.scheme = data.scheme;
        // Room for keycaps below the window, only for a recording that presses keys.
        self.el.classList.toggle(
          "term--keys",
          data.frames.some(function (f) {
            return f.k && f.k.length;
          }),
        );
        self.images = {};
        Object.keys(data.img || {}).forEach(function (id) {
          var image = data.img[id];
          self.images[id] = { url: "data:image/png;base64," + image.png, cols: image.cols, rows: image.rows, photo: image.photo };
        });
        self.total = data.frames.reduce(function (t, f) {
          return t + f.ms;
        }, 0);
        // Until it plays, show the finished session as the poster.
        self.index = self.frames.length - 1;
        self.fit();
        self.show(self.index, true);
        return true;
      })
      .catch(function () {
        if (self.loading === loading) {
          self.loading = null;
          self.frames = null;
          if (self.el.isConnected) self.screen.textContent = "Recording unavailable.";
        }
        return false;
      });
    this.loading = loading;
    return loading;
  };

  // Forgets the recording and stops its download, so the next `load` takes the one the figure then
  // has. What is drawn stays until that one is here.
  Replay.prototype.release = function () {
    this.pause();
    if (this.cancel) this.cancel.abort();
    this.loading = null;
  };

  // Drops the drawn screen of a figure far off screen, which the page can draw again when it nears.
  Replay.prototype.unload = function () {
    this.release();
    this.screen.replaceChildren();
    this.frames = null;
    this.shownKeys = null;
  };

  // Natural width of the recording's columns in this font at `size`.
  Replay.prototype.advance = function (size) {
    var probe = document.createElement("span");
    probe.textContent = "0".repeat(this.cols);
    probe.style.fontSize = size + "px";
    probe.style.letterSpacing = "0";
    this.screen.appendChild(probe);
    // Its laid out width, which the camera's zoom does not change.
    var width = parseFloat(getComputedStyle(probe).width);
    probe.remove();
    return width;
  };

  // Each cell is exactly the figure's width over the columns, and a row is a
  // whole number of pixels about 13/6 cells tall, the same in any font, so the
  // stylesheet can reserve the height before the recording loads. Hinting
  // makes a font's advance drift from its size, so letter spacing takes up the
  // difference and text runs land on the same grid as everything else.
  Replay.prototype.fit = function () {
    if (!this.cols) return;
    var pad = getComputedStyle(this.el);
    var width = this.el.getBoundingClientRect().width - parseFloat(pad.paddingLeft) - parseFloat(pad.paddingRight);
    // A figure hidden by the other color scheme has no width to fit yet.
    if (!(width > 0)) return;
    var cell = width / this.cols;
    var size = (100 * width) / this.advance(100);
    var spacing = cell - this.advance(size) / this.cols;
    var row = Math.round((cell * 13) / 6);
    var s = this.screen.style;
    var grid = this.window.style;
    s.fontSize = size + "px";
    s.letterSpacing = spacing + "px";
    grid.setProperty("--cell", cell + "px");
    grid.setProperty("--row", row + "px");
    grid.setProperty("--half", Math.round(row / 2) + "px");
    grid.setProperty("--stroke", Math.max(1, Math.round(size * 0.08)) + "px");
    this.cell = cell;
    this.row = row;
    this.el.style.height = row * this.rows + "px";
    this.pointer.style.height = Math.round(row * 1.15) + "px";
    this.place();
    this.size = null;
    if (!this.frames) return;
    this.resize(this.index);
    this.film();
  };

  // Sizes the window to frame `n`, which may be smaller than the recording.
  Replay.prototype.resize = function (n) {
    var f = this.frames[n];
    var size = (f.cols || this.cols) + "x" + (f.rows || this.rows);
    if (size === this.size) return;
    this.size = size;
    this.window.style.width = this.cell * (f.cols || this.cols) + "px";
    this.screen.style.height = this.row * (f.rows || this.rows) + "px";
  };

  // Puts the pointer's tip in the middle of the cell it points at, or hides it.
  Replay.prototype.place = function () {
    if (!this.at || !this.cell) {
      this.pointer.setAttribute("hidden", "");
      return;
    }
    this.pointer.removeAttribute("hidden");
    this.pointer.style.transform =
      "translate(" + (this.at[0] + 0.4) * this.cell + "px," + (this.at[1] + 0.35) * this.row + "px)";
  };

  // While a recording that says where smelt's cursor is plays, the camera zooms in and follows it.
  // It moves only when the cursor nears the edge of the view, and shows everything once it stops.
  // It never zooms in on the mouse, which moves things across the screen, but on a phone it follows it.
  Replay.prototype.film = function () {
    if (!this.frames || !this.cell) return;
    var n = this.index;
    while (n && this.frames[n].c === undefined) n--;
    var cursor = this.frames[n].c;
    if (cursor === undefined && !this.at) return;
    var zoom = this.playing && !this.at ? ZOOM : 1;
    var on = this.at || cursor;
    var size = [this.cell * this.cols, this.row * this.rows];
    // On a phone the figure is wider than the box it scrolls in, and the camera fills that box.
    var box = this.el.parentElement;
    var left = this.playing ? box.scrollLeft : 0;
    var seen = this.playing ? [Math.min(size[0], box.clientWidth), size[1]] : size;
    var at = on && [(on[0] + 0.5) * this.cell * zoom, (on[1] + 0.5) * this.row * zoom];
    this.view = this.view.map(function (from, i) {
      if (at) from = Math.min(Math.max(from, at[i] - seen[i] * (1 - MARGIN)), at[i] - seen[i] * MARGIN);
      return Math.min(Math.max(from, 0), size[i] * zoom - seen[i]);
    });
    var x = left - this.view[0];
    this.scene.style.transform = "translate(" + x + "px," + -this.view[1] + "px) scale(" + zoom + ")";
    this.keys.style.transform = "translateX(" + (left + seen[0] - size[0]) + "px)";
  };

  // What the frames after the drawn one, up to `n`, change in all: like `l`, null where nothing did.
  Replay.prototype.changes = function (n) {
    var all = this.frames[this.index + 1].l;
    for (var i = this.index + 2; i <= n; i++) {
      var before = all;
      all = this.frames[i].l.map(function (line, k) {
        return line === null && k < before.length ? before[k] : line;
      });
    }
    return all;
  };

  // Draws frame `n`. Lines are stored as diffs, so a jump redraws from the start.
  Replay.prototype.show = function (n, jump) {
    var rows = this.screen.children;
    var style = getComputedStyle(this.el);
    var light = style.getPropertyValue("--term-scheme").trim() === "light";
    // What was recorded on a light terminal already has light colors. A session that turns light
    // part way changes every line.
    var flipped = light && (this.frames[n].s || this.scheme) !== "light";
    jump = jump || flipped !== this.flipped;
    this.flipped = flipped;
    var ink = { fg: style.getPropertyValue("--term-fg").trim(), bg: style.getPropertyValue("--term-bg").trim() };
    var images = this.images;
    var render = function (line) {
      return renderLine(line, light, flipped, images, ink);
    };
    if (jump) {
      var lines = [];
      for (var i = 0; i <= n; i++) {
        var l = this.frames[i].l;
        lines.length = l.length;
        for (var j = 0; j < l.length; j++) if (l[j] !== null) lines[j] = l[j];
      }
      this.screen.replaceChildren.apply(this.screen, lines.map(render));
    } else {
      var diff = this.changes(n);
      while (rows.length > diff.length) this.screen.lastChild.remove();
      for (var k = 0; k < diff.length; k++) {
        if (diff[k] === null && k < rows.length) continue;
        var row = render(diff[k] || "");
        if (k < rows.length) this.screen.replaceChild(row, rows[k]);
        else this.screen.appendChild(row);
      }
    }
    this.resize(n);
    var at = jump ? null : this.at;
    for (var q = jump ? 0 : this.index + 1; q <= n; q++) if (this.frames[q].p) at = this.frames[q].p;
    if (at !== this.at) {
      this.at = at;
      this.place();
    }
    var keys = this.frames[n].k || [];
    if (keys.join("\n") !== this.shownKeys) {
      this.shownKeys = keys.join("\n");
      this.keys.replaceChildren.apply(
        this.keys,
        keys.map(function (k) {
          var cap = document.createElement("kbd");
          cap.textContent = k;
          return cap;
        }),
      );
    }
    this.index = n;
    this.film();
  };

  // Shows the next frame at `due`, but leaves the page `rest` ms for everything else first. A page
  // that cannot keep up skips frames, so it still answers clicks.
  Replay.prototype.tick = function (due, rest) {
    var self = this;
    var turn = this.turn;
    this.timer = setTimeout(
      function () {
        var start = performance.now();
        var last = self.frames.length - 1;
        var next = self.index + 1;
        if (next > last) {
          if (self.el.hasAttribute("data-once")) {
            self.pause();
            self.el.dispatchEvent(new Event("ended"));
            return;
          }
          next = 0;
          due = start;
        }
        while (next && next < last && due + self.frames[next].ms <= start) due += self.frames[next++].ms;
        self.show(next, !next);
        // Once this frame is on screen, what it took is known.
        requestAnimationFrame(function () {
          setTimeout(function () {
            if (turn === self.turn) self.tick(due + self.frames[self.index].ms, 2 * (performance.now() - start));
          });
        });
      },
      Math.max(due - performance.now(), rest),
    );
  };

  Replay.prototype.play = function () {
    var self = this;
    this.load().then(function (loaded) {
      if (!loaded || !self.frames) return;
      // A figure marked data-hover plays only while its page says it is hovered.
      if (self.playing || reducedMotion || !self.visible || document.hidden) return;
      if (self.el.hasAttribute("data-hover") && !self.hovered) return;
      self.playing = true;
      if (self.index === self.frames.length - 1) self.show(0, true);
      self.tick(performance.now() + self.frames[self.index].ms, 0);
    });
  };

  Replay.prototype.pause = function () {
    clearTimeout(this.timer);
    this.turn++;
    this.playing = false;
    this.film();
  };

  var replays = [];
  // Toggling the site's color scheme repaints the screens in the new palette.
  new MutationObserver(function () {
    replays.forEach(function (r) {
      if (r.frames) r.show(r.index, true);
    });
  }).observe(document.documentElement, { attributes: true, attributeFilter: ["data-scheme"] });
  document.addEventListener("visibilitychange", function () {
    replays.forEach(function (r) {
      if (document.hidden) r.pause();
      else if (r.visible) r.play();
    });
  });

  function whenIdle(fn) {
    if (window.requestIdleCallback) requestIdleCallback(fn, { timeout: 4000 });
    else setTimeout(fn, 2000);
  }

  function initReplays() {
    var seen = new IntersectionObserver(
      function (entries) {
        entries.forEach(function (e) {
          var r = e.target.__replay;
          if (!r) return;
          r.visible = e.isIntersecting;
          if (r.visible) r.play();
          else r.pause();
        });
      },
      { threshold: 0.1 },
    );
    var near = new IntersectionObserver(
      function (entries) {
        entries.forEach(function (e) {
          var r = e.target.__replay;
          if (!r) return;
          if (e.isIntersecting) r.load();
          else if (e.target.hasAttribute("data-lazy") && !r.hovered) r.unload();
        });
      },
      { rootMargin: "800px" },
    );
    var resized = new ResizeObserver(function (entries) {
      entries.forEach(function (e) {
        if (e.target.__replay) e.target.__replay.fit();
      });
    });
    function mount(el) {
      var r = (el.__replay = new Replay(el));
      replays.push(r);
      seen.observe(el);
      near.observe(el);
      resized.observe(el);
      // The recording for the other color scheme is hidden, so it never scrolls
      // into view and `near` never loads it. Fetch it when the browser is idle,
      // so switching schemes shows it at once.
      if (el.dataset.scheme) whenIdle(function () { r.load(true); });
    }
    function unmount(el) {
      var r = el.__replay;
      if (!r) return;
      r.visible = false;
      r.unload();
      r.window.replaceWith(r.screen);
      r.keys.remove();
      seen.unobserve(el);
      near.unobserve(el);
      resized.unobserve(el);
      replays.splice(replays.indexOf(r), 1);
      el.__replay = null;
    }
    window.smeltReplay = { mount: mount, unmount: unmount };
  }

  initReplays();
})();
