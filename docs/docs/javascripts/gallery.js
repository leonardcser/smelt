// The plugin gallery: cards from assets/gallery.json, each opening its details and a recording.
(function () {
  var REPO = "https://github.com/leonardcser/smelt/blob/main/";

  function el(tag, cls, text) {
    var e = document.createElement(tag);
    if (cls) e.className = cls;
    if (text !== undefined) e.textContent = text;
    return e;
  }

  function figure(src) {
    var f = el("figure", "term");
    f.dataset.replay = src;
    f.setAttribute("markdown", "0");
    var pre = el("pre", "term__screen");
    pre.setAttribute("aria-hidden", "true");
    f.appendChild(pre);
    return f;
  }

  // A paragraph of a plugin's comment, its `backticked` words as code.
  function prose(text) {
    var p = el("p");
    text.split("`").forEach(function (part, i) {
      p.appendChild(i % 2 ? el("code", "", part) : document.createTextNode(part));
    });
    return p;
  }

  // Lua source as a highlighted code block, with the token classes the theme colors.
  var KEYWORDS = /^(and|break|do|else|elseif|end|for|function|goto|if|in|local|not|or|repeat|return|then|until|while)$/;
  var CONSTANTS = /^(nil|true|false)$/;
  var TOKEN = /(--\[(=*)\[[\s\S]*?\]\2\]|--[^\n]*)|("(?:\\.|[^"\\\n])*"|'(?:\\.|[^'\\\n])*'|\[(=*)\[[\s\S]*?\]\4\])|(\b\d+(?:\.\d+)?\b)|([A-Za-z_]\w*)/g;
  function code(source) {
    var pre = el("pre");
    var block = el("code");
    var at = 0;
    function plain(text) {
      if (text) block.appendChild(document.createTextNode(text));
    }
    source.replace(TOKEN, function (match, comment, _c, string, _s, number, word, offset) {
      plain(source.slice(at, offset));
      at = offset + match.length;
      var cls = comment ? "c1" : string ? "s2" : number ? "mi" : KEYWORDS.test(word) ? "k" : CONSTANTS.test(word) ? "kc" : null;
      if (cls) block.appendChild(el("span", cls, match));
      else plain(match);
      return match;
    });
    plain(source.slice(at));
    pre.appendChild(block);
    var wrap = el("div", "highlight");
    wrap.appendChild(pre);
    return wrap;
  }

  // Where there is a pointer, a card plays while hovered or focused; without one, while on screen.
  var hovers = window.matchMedia("(hover: hover)").matches;

  function init() {
    var root = document.getElementById("gallery");
    if (!root) return;
    var base = root.dataset.base;
    root.replaceChildren(el("p", "gallery__status", "Loading plugins…"));
    root.setAttribute("aria-busy", "true");

    function json(url) {
      return fetch(url, { signal: AbortSignal.timeout(15000) }).then(function (r) {
        if (!r.ok) throw new Error("HTTP " + r.status);
        return r.json();
      });
    }

    // Posters are optional: a failed poster request must not hide the plugin list.
    Promise.all([json(root.dataset.items), hovers ? json(base + "stills.json").catch(function () { return {}; }) : null])
      .then(function (loaded) { build(root, base, loaded[0], loaded[1]); })
      .catch(function () {
        if (window.smeltReplay) root.querySelectorAll("[data-replay]").forEach(function (f) { window.smeltReplay.unmount(f); });
        var retry = el("button", "gallery__chip", "Retry");
        retry.type = "button";
        retry.onclick = init;
        var message = el("p", "gallery__status", "Could not load plugins. ");
        message.setAttribute("role", "alert");
        message.appendChild(retry);
        root.replaceChildren(message);
      })
      .finally(function () { root.removeAttribute("aria-busy"); });
  }

  function build(root, base, data, stills) {
    var items = data.items;
    var bySlug = {};
    items.forEach(function (i) { bySlug[i.slug] = i; });
    var active = "All";
    var query = "";

    var bar = el("div", "gallery__bar");
    var search = el("input", "gallery__search");
    search.type = "search";
    search.placeholder = "Search " + items.length + " plugins";
    search.setAttribute("aria-label", "Search plugins");
    var chips = el("div", "gallery__chips");
    bar.append(search, chips);

    var empty = el("p", "gallery__empty", "No plugin matches.");
    empty.hidden = true;
    var dialog = el("dialog", "gallery__dialog");

    function chip(name) {
      var n = name === "All" ? items.length : items.filter(function (i) { return i.category === name; }).length;
      var b = el("button", "gallery__chip", name + " ");
      b.type = "button";
      b.appendChild(el("span", "", String(n)));
      b.setAttribute("aria-pressed", name === active ? "true" : "false");
      b.onclick = function () { choose(name); };
      return b;
    }

    function choose(name) {
      active = name;
      query = search.value = "";
      refresh();
    }

    function card(item) {
      var a = el("a", "gallery__card");
      a.href = "#" + item.slug;
      a.dataset.slug = item.slug;
      var thumb = el("div", "gallery__thumb");
      var fig = figure(base + item.slug + ".json");
      if (hovers) {
        fig.setAttribute("data-hover", "");
        fig.setAttribute("data-lazy", "");
        fig.__data = stills[item.slug];
      }
      thumb.appendChild(fig);
      // The caption is the name and the command; the summary is in the tooltip and the dialog.
      a.title = item.summary;
      var body = el("div", "gallery__body");
      body.appendChild(el("strong", "", item.title));
      if (item.command) body.appendChild(el("code", "gallery__command", item.command));
      a.append(thumb, body);
      if (hovers) {
        var play = function () {
          var r = fig.__replay;
          if (!r || r.hovered) return;
          r.hovered = true;
          r.unload();
          fig.__data = null;
          r.visible = true;
          r.play();
        };
        var stop = function () {
          var r = fig.__replay;
          if (!r || !r.hovered) return;
          r.hovered = false;
          r.unload();
          fig.__data = stills[item.slug];
          r.load();
        };
        a.addEventListener("mouseenter", play);
        a.addEventListener("focus", play);
        a.addEventListener("mouseleave", stop);
        a.addEventListener("blur", stop);
      }
      a.addEventListener("click", function (e) {
        e.preventDefault();
        open(item);
      });
      return a;
    }

    // Every section is a heading, a line on what it holds and a connected grid of cards. The first,
    // Featured, repeats cards from the others.
    var sections = [{ name: "Featured", blurb: "A few to try first.", featured: true, items: data.featured.map(function (s) { return bySlug[s]; }) }].concat(
      data.sections.map(function (s) {
        return { name: s.name, blurb: s.blurb, items: items.filter(function (i) { return i.category === s.name; }) };
      }),
    );
    sections.forEach(function (sec) {
      sec.el = el("section", "gallery__section");
      var head = el("header", "gallery__title");
      head.append(el("h2", "", sec.name), el("p", "", sec.blurb));
      var grid = el("div", "gallery__grid");
      sec.cards = sec.items.map(function (item) {
        var c = card(item);
        grid.appendChild(c);
        return { item: item, el: c };
      });
      sec.el.append(head, grid);
    });

    root.replaceChildren.apply(root, [bar].concat(sections.map(function (s) { return s.el; }), [empty, dialog]));
    // Each card's recording loads and plays only while the card is on screen or hovered.
    root.querySelectorAll(".gallery__card figure").forEach(function (f) { window.smeltReplay.mount(f); });

    function refresh() {
      chips.replaceChildren.apply(chips, ["All"].concat(data.sections.map(function (s) { return s.name; })).map(chip));
      var q = query.trim().toLowerCase();
      var shown = 0;
      sections.forEach(function (sec) {
        var any = 0;
        sec.cards.forEach(function (c) {
          var hit = q
            ? !sec.featured && (c.item.title + " " + c.item.summary + " " + (c.item.command || "") + " " + c.item.category).toLowerCase().indexOf(q) >= 0
            : sec.featured ? active === "All" : active === "All" || c.item.category === active;
          c.el.hidden = !hit;
          if (hit) any++;
        });
        sec.el.hidden = any === 0;
        if (!sec.featured) shown += any;
      });
      // A search lists its matches without the section headings.
      root.classList.toggle("is-searching", q !== "");
      empty.hidden = shown > 0;
    }
    search.oninput = function () { query = search.value; refresh(); };
    refresh();

    function close() {
      if (dialog.open) dialog.close();
    }
    dialog.addEventListener("close", function () {
      var live = dialog.querySelector("figure");
      if (live) window.smeltReplay.unmount(live);
      dialog.replaceChildren();
      if (location.hash) history.replaceState(null, "", location.pathname + location.search);
    });
    dialog.addEventListener("click", function (e) {
      if (e.target === dialog) close();
    });

    function open(item) {
      var head = el("header", "gallery__head");
      var close_ = el("button", "gallery__close", "×");
      close_.type = "button";
      close_.setAttribute("aria-label", "Close");
      close_.onclick = close;
      head.append(el("h2", "", item.title), close_);

      var facts = [item.category];
      if (item.command) facts.push(item.command);
      facts.push(item.bundled ? "bundled with smelt" : "copy to ~/.config/smelt/lua/ and require it");
      var tags = el("p", "gallery__tags", facts.join(" \u00b7 "));

      var body = el("div", "gallery__details");
      body.append(head, tags, prose(item.summary));
      if (item.detail) body.appendChild(prose(item.detail));
      if (item.code) {
        var file = el("div", "gallery__file");
        var name = el("span", "", item.source.split("/").pop());
        var link = el("a", "", "GitHub");
        link.href = REPO + item.source;
        file.append(name, link);
        body.append(file, code(item.code));
      }
      var previous = dialog.querySelector("figure");
      if (previous) window.smeltReplay.unmount(previous);
      var live = figure(base + item.slug + ".json");
      dialog.replaceChildren(live, body);
      window.smeltReplay.mount(live);
      if (!dialog.open) dialog.showModal();
      history.replaceState(null, "", "#" + item.slug);
    }

    function fromHash() {
      var wanted = items.filter(function (i) { return "#" + i.slug === location.hash; })[0];
      if (wanted) open(wanted);
      else close();
    }
    window.addEventListener("hashchange", fromHash);
    fromHash();
  }

  init();
})();
