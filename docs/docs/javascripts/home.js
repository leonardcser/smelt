// Homepage behavior: the install method tabs and copy buttons, and the field
// of cells behind the hero.
(function () {
  function initTabs() {
    var tabs = document.querySelectorAll(".installer [role=tab]");
    tabs.forEach(function (tab) {
      tab.addEventListener("click", function () {
        tabs.forEach(function (other) {
          var selected = other === tab;
          other.setAttribute("aria-selected", selected);
          document.getElementById(other.getAttribute("aria-controls")).hidden = !selected;
        });
      });
    });
  }

  function initCopy() {
    document.querySelectorAll("[data-copy]").forEach(function (button) {
      button.addEventListener("click", function () {
        navigator.clipboard.writeText(button.dataset.copy).then(
          function () {
            button.dataset.state = "copied";
            setTimeout(function () {
              delete button.dataset.state;
            }, 1600);
          },
          function () {},
        );
      });
    });
  }

  // A still field of cells on the page's grid: faint lines and, given a
  // --band of rows, embers along the bottom like the pixels of the logo's
  // flame. Cells stretch a hair off --cell so that whole columns span the
  // rails and whole rows the layer, and the layer's top and bottom edges are
  // left to the page's own lines. Cells are counted from the left rail and
  // the bottom, so a resize keeps every cluster in place.
  function initField() {
    var FLOOR = 0.3; // noise level where the bottom row starts to glow: most of it
    var CEIL = 0.85; // where the band's top row does: a few of it
    var SPARK = 0.3; // share of cells just above the band that carry a spark
    var RISE = 2.5; // rows over which the sparks thin out by e

    // A per-cell hash in [0, 1).
    function hash(x, y) {
      var n = Math.sin(x * 127.1 + y * 311.7) * 43758.5453;
      return n - Math.floor(n);
    }

    // Smooth value noise: lattice hashes blended with a smoothstep.
    function noise(x, y) {
      var x0 = Math.floor(x), y0 = Math.floor(y);
      var fx = x - x0, fy = y - y0;
      var sx = fx * fx * (3 - 2 * fx), sy = fy * fy * (3 - 2 * fy);
      var top = hash(x0, y0) + (hash(x0 + 1, y0) - hash(x0, y0)) * sx;
      var bottom = hash(x0, y0 + 1) + (hash(x0 + 1, y0 + 1) - hash(x0, y0 + 1)) * sx;
      return top + (bottom - top) * sy;
    }

    // Pixel offsets of the lines between whole cells of about `size` that
    // fill `span` from `start`, extended by whole cells over [0, end).
    function lines(start, span, size, end) {
      var count = Math.max(1, Math.round(span / size));
      var step = span / count;
      var first = Math.floor(-start / step);
      var last = Math.ceil((end - start) / step);
      var out = [];
      for (var i = first; i <= last; i++) out.push({ index: i, at: Math.round(start + i * step) });
      return out;
    }

    function draw(el) {
      var css = getComputedStyle(el);
      var size = parseFloat(css.getPropertyValue("--cell")) || 12;
      var band = parseFloat(css.getPropertyValue("--band")) || 0;
      // The scheme's ramp, from a cooling ember to white heat.
      var heats = css.getPropertyValue("--heat").split(",").map(function (c) {
        return c.trim();
      });
      var box = el.getBoundingClientRect();
      var width = Math.round(box.width);
      var height = Math.round(box.height);
      var scale = window.devicePixelRatio || 1;
      el.width = Math.round(width * scale);
      el.height = Math.round(height * scale);
      var ctx = el.getContext("2d");
      ctx.scale(scale, scale);

      // Columns run between the rails' own pixels, rows over the full height.
      var rail = document.querySelector(".home__column");
      var edge = rail ? rail.getBoundingClientRect() : box;
      var left = Math.round(edge.left - box.left);
      var right = Math.round(edge.right - box.left) - 1;
      var cols = lines(left, right - left, size, width);
      var rows = lines(0, height, size, height).filter(function (line) {
        return line.at >= 0 && line.at <= height;
      });

      ctx.fillStyle = css.color;
      cols.forEach(function (line) {
        ctx.fillRect(line.at, 0, 1, height);
      });
      rows.slice(1, -1).forEach(function (line) {
        ctx.fillRect(0, line.at, width, 1);
      });
      if (!band) {
        el.dataset.drawn = "";
        return;
      }

      // Row r counts up from the bottom. In the band the glow thins toward
      // its top; above it, lone sparks rise and fade.
      var count = rows.length - 1;
      for (var j = 0; j < count; j++) {
        var r = count - 1 - j;
        var top = j ? rows[j].at + 1 : 0;
        var bottom = rows[j + 1].at;
        var t = r / (band - 1);
        var shore = FLOOR + (CEIL - FLOOR) * t * t;
        var lift = r - band + 1;
        for (var i = 0; i + 1 < cols.length; i++) {
          var cx = cols[i].index;
          var heat;
          if (lift <= 0) {
            var v = 0.65 * noise(cx / 5, r / 3) + 0.35 * noise(cx / 2, r / 1.4);
            heat = (v - shore) / (1 - FLOOR);
            if (heat <= 0) continue;
          } else {
            var odds = SPARK * Math.exp(-(lift - 1) / RISE);
            if (hash(cx, r) >= odds) continue;
            heat = 0.08 * Math.exp(-(lift - 1) / RISE);
          }
          ctx.fillStyle = heats[Math.min(heats.length - 1, Math.floor(heat * 1.6 * heats.length))];
          ctx.fillRect(cols[i].at + 1, top, cols[i + 1].at - cols[i].at - 1, bottom - top);
        }
      }
      el.dataset.drawn = "";
    }

    var layers = document.querySelectorAll(".field");
    if (!layers.length) return;
    var redraw = function () {
      layers.forEach(draw);
    };
    new ResizeObserver(redraw).observe(document.querySelector(".home"));
    // The lines and embers take the scheme's colors, so a scheme switch
    // repaints them.
    new MutationObserver(redraw).observe(document.body, {
      attributes: true,
      attributeFilter: ["data-md-color-scheme"],
    });
  }

  initTabs();
  initCopy();
  initField();
})();
