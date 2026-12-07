// bitgit docs: theme switch, copy buttons, console highlighting, table of contents.
(function () {
  "use strict";
  var root = document.documentElement;
  var KEY = "bitgit-theme";

  // Theme: "auto" follows the system; "light" / "dark" are stored.
  var media = window.matchMedia("(prefers-color-scheme: dark)");
  function stored() {
    try { return localStorage.getItem(KEY) || "auto"; } catch (e) { return "auto"; }
  }
  function apply(mode) {
    var dark = mode === "dark" || (mode === "auto" && media.matches);
    root.setAttribute("data-theme", dark ? "dark" : "light");
    var btn = document.getElementById("theme");
    if (btn) {
      btn.textContent = btn.getAttribute("data-" + mode);
      btn.setAttribute("data-mode", mode);
    }
  }
  apply(stored());
  media.addEventListener("change", function () { apply(stored()); });

  document.addEventListener("DOMContentLoaded", function () {
    var btn = document.getElementById("theme");
    apply(stored());
    btn.addEventListener("click", function () {
      var next = { auto: "light", light: "dark", dark: "auto" }[btn.getAttribute("data-mode")] || "auto";
      try { if (next === "auto") localStorage.removeItem(KEY); else localStorage.setItem(KEY, next); } catch (e) {}
      apply(next);
    });

    // The two languages share section ids: switching keeps the current section.
    document.querySelectorAll(".topbar a[hreflang]").forEach(function (a) {
      a.addEventListener("click", function () {
        spy();
        var cur = document.querySelector(".toc a[aria-current]");
        if (cur) a.setAttribute("href", a.getAttribute("href").split("#")[0] + cur.getAttribute("href"));
      });
    });

    // Console blocks: "$ " lines are commands, the rest is output.
    function esc(s) {
      return s.replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;");
    }
    document.querySelectorAll("pre.console").forEach(function (pre) {
      pre.innerHTML = pre.textContent.split("\n").map(function (line) {
        if (line.indexOf("$ ") === 0) {
          var hash = line.indexOf("   # ");
          if (hash > 0) {
            return '<span class="out">$ </span><span class="cmd">' + esc(line.slice(2, hash)) +
              '</span><span class="cmt">' + esc(line.slice(hash)) + "</span>";
          }
          return '<span class="out">$ </span><span class="cmd">' + esc(line.slice(2)) + "</span>";
        }
        return line ? '<span class="out">' + esc(line) + "</span>" : "";
      }).join("\n");
    });

    // Copy buttons. In a console block only the commands are copied.
    var label = root.lang.indexOf("zh") === 0 ? ["复制", "已复制"] : ["Copy", "Copied"];
    document.querySelectorAll(".code").forEach(function (box) {
      var pre = box.querySelector("pre");
      var b = document.createElement("button");
      b.type = "button";
      b.className = "copy";
      b.textContent = label[0];
      b.setAttribute("aria-label", label[0]);
      b.addEventListener("click", function () {
        var text = pre.textContent;
        if (pre.classList.contains("console")) {
          text = text.split("\n").filter(function (l) { return l.indexOf("$ ") === 0; })
            .map(function (l) { var i = l.indexOf("   # "); return (i > 0 ? l.slice(2, i) : l.slice(2)).trimEnd(); })
            .join("\n");
        }
        function ok() {
          b.textContent = label[1];
          b.classList.add("done");
          setTimeout(function () { b.textContent = label[0]; b.classList.remove("done"); }, 1500);
        }
        if (navigator.clipboard && window.isSecureContext) {
          navigator.clipboard.writeText(text.replace(/\n+$/, "")).then(ok, function () {});
        } else {
          var t = document.createElement("textarea");
          t.value = text; t.setAttribute("readonly", ""); t.style.position = "fixed"; t.style.opacity = "0";
          document.body.appendChild(t); t.select();
          try { document.execCommand("copy"); ok(); } catch (e) {}
          document.body.removeChild(t);
        }
      });
      box.appendChild(b);
    });

    // Table of contents: collapsed on narrow screens, highlights the current section.
    var toc = document.querySelector(".toc details");
    var narrow = window.matchMedia("(max-width: 900px)");
    function fit() { if (narrow.matches) toc.removeAttribute("open"); else toc.setAttribute("open", ""); }
    fit();
    narrow.addEventListener("change", fit);
    toc.addEventListener("click", function (e) {
      if (e.target.tagName === "A" && narrow.matches) toc.removeAttribute("open");
    });

    var links = Array.prototype.slice.call(toc.querySelectorAll("a[href^='#']"));
    var targets = links.map(function (a) { return document.getElementById(a.getAttribute("href").slice(1)); });
    function spy() {
      var y = window.scrollY + 90, cur = 0;
      targets.forEach(function (t, i) { if (t && t.offsetTop <= y) cur = i; });
      links.forEach(function (a, i) {
        if (i === cur) a.setAttribute("aria-current", "true"); else a.removeAttribute("aria-current");
      });
    }
    window.addEventListener("scroll", spy, { passive: true });
    window.addEventListener("load", spy);
    spy();
  });
})();
