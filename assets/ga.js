/* Visit counting for this website (Google Analytics). This file is only on the website: the ntfs-ai
   program does not contain it and sends nothing.
   It loads Google's script only on the live site, and not at all when the browser asks not to be tracked
   (Global Privacy Control or Do Not Track) or is driven by automation. */
(function () {
  var ID = "G-6BQ9FYPK9K";
  var LIVE_HOST = "ntfs-ai.abediaz.ai";
  if (location.hostname !== LIVE_HOST) return;
  if (navigator.webdriver === true) return;
  if (navigator.globalPrivacyControl === true) return;
  if (navigator.doNotTrack === "1" || window.doNotTrack === "1") return;

  window.dataLayer = window.dataLayer || [];
  window.gtag = function () { window.dataLayer.push(arguments); };
  window.gtag("js", new Date());
  window.gtag("config", ID);
  var s = document.createElement("script");
  s.async = true;
  s.src = "https://www.googletagmanager.com/gtag/js?id=" + ID;
  document.head.appendChild(s);

  function send(name, params) { try { window.gtag("event", name, params || {}); } catch (e) {} }

  /* Where on the page something happened: the nearest section, the hero, or the header or footer. */
  function place(el) {
    var sec = el.closest("section[id], .hero, .hero-demo, header, footer, nav, .legal");
    if (!sec) return "page";
    if (sec.id) return sec.id;
    if (sec.classList.contains("hero-demo")) return "hero-install";
    if (sec.classList.contains("hero")) return "hero";
    if (sec.classList.contains("legal")) return "footer";
    return sec.tagName.toLowerCase();
  }
  function firstLine(t) { return String(t || "").trim().split("\n")[0].slice(0, 100); }

  function start() {
    var REPO = "https://github.com/abe238/ntfs-ai";
    document.addEventListener("click", function (ev) {
      /* The strip and footer that link Abe's projects are shadow roots: the path reaches inside them. */
      var t = (ev.composedPath && ev.composedPath()[0]) || ev.target;
      if (!t || !t.closest) return;
      var copy = t.closest(".copy");
      if (copy) { send("copy_install", { command: copy.getAttribute("data-event") || firstLine(copy.getAttribute("data-copy")), location: place(copy) }); return; }
      var ask = t.closest(".ask");
      if (ask) { send("example_click", { request: ask.textContent.trim().slice(0, 100) }); return; }
      if (t.closest("#ask-out summary")) { send("commands_open", { location: "agents" }); return; }
      var a = t.closest("a[href]");
      if (!a) return;
      var href = a.getAttribute("href");
      if (href.indexOf(REPO + "/releases") === 0) send("release_download", { link: href.slice(REPO.length, REPO.length + 100), location: place(a) });
      else if (href === REPO || href.indexOf(REPO + "/") === 0) send("repo_click", { link: href.slice(REPO.length) || "/", location: place(a) });
      else if (a.closest(".abe-net, .abe-foot")) send("project_click", { link: a.hostname, location: place(a) });
      else if (href.charAt(0) === "#") send("menu_click", { link: href, location: place(a) });
    });
    /* Commands selected and copied by hand, where there is no Copy button. */
    document.addEventListener("copy", function () {
      var sel = window.getSelection(), n = sel && sel.anchorNode;
      var el = n && (n.nodeType === 1 ? n : n.parentElement);
      var pre = el && el.closest("pre");
      if (pre) send("copy_install", { command: firstLine(sel.toString()), location: place(pre) });
    });

    /* Which sections people reach: each one is reported once per page view. A tall section never shows 30% of
       itself on a phone, so half a screen of it counts too. */
    if ("IntersectionObserver" in window) {
      var seen = {};
      var io = new IntersectionObserver(function (entries) {
        entries.forEach(function (e) {
          if (!e.isIntersecting || seen[e.target.id]) return;
          if (e.intersectionRatio < 0.3 && e.intersectionRect.height < window.innerHeight / 2) return;
          seen[e.target.id] = true;
          send("section_view", { section: e.target.id });
        });
      }, { threshold: [0.05, 0.1, 0.15, 0.2, 0.3] });
      Array.prototype.forEach.call(document.querySelectorAll("main section[id]"), function (el) { io.observe(el); });
    }
  }
  if (document.readyState === "loading") document.addEventListener("DOMContentLoaded", start);
  else start();
})();
