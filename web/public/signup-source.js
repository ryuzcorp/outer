/* First-touch signup attribution for Outer.
 *
 * No cookies, no localStorage, no fingerprinting: this script only reads the
 * current URL, the referrer host and the page language, and appends them as
 * query params to links. The server stores them on the new account row the
 * first time someone signs up, and never updates them after.
 *
 * Collected on every page (URL params win, derived values fill the gaps):
 *   utm_source, utm_medium, utm_campaign, ref   from the URL
 *   src_ref   the external referrer host (same-origin referrers ignored)
 *   src_lang  document.documentElement.lang
 *
 * Decorated links (existing params are never overwritten):
 *   - every link to /console (any path under it) gets all collected values
 *   - same-origin internal links keep the campaign set so a visitor who
 *     lands on a guide with ?utm_source=x still carries it to the landing
 */

(function () {
  "use strict";

  var CONSOLE_PREFIX = "/console";
  var PARAMS = ["utm_source", "utm_medium", "utm_campaign", "ref", "src_ref", "src_lang"];
  var INTERNAL = ["utm_source", "utm_medium", "utm_campaign", "ref", "src_ref", "src_lang"];

  function collect() {
    var found = {};
    var search;
    try {
      search = new URLSearchParams(window.location.search);
    } catch (e) {
      return found;
    }
    PARAMS.forEach(function (name) {
      var value = search.get(name);
      if (value !== null && value !== "") found[name] = value;
    });
    if (!found.src_ref) {
      var host = referrerHost();
      if (host !== null) found.src_ref = host;
    }
    if (!found.src_lang) {
      var lang = document.documentElement.lang;
      if (lang) found.src_lang = lang;
    }
    return found;
  }

  function referrerHost() {
    var ref = document.referrer;
    if (!ref) return null;
    try {
      var url = new URL(ref);
      if (url.origin === window.location.origin) return null;
      return url.hostname || null;
    } catch (e) {
      return null;
    }
  }

  function decorate(attrib) {
    var names = Object.keys(attrib);
    if (names.length === 0) return;
    var links = document.querySelectorAll("a[href]");
    for (var i = 0; i < links.length; i++) {
      apply(links[i], attrib, names);
    }
  }

  function apply(link, attrib, names) {
    var href = link.getAttribute("href");
    // In-page anchors stay in-page: absolutizing them would turn a same-
    // document jump into a cross-document navigation.
    if (!href || href[0] === "#") return;
    var url;
    try {
      url = new URL(href, window.location.href);
    } catch (e) {
      return;
    }
    // Only decorate web links: mailto:, tel:, javascript: and friends keep
    // their meaning untouched.
    if (url.protocol !== "http:" && url.protocol !== "https:") return;
    var sameOrigin = url.origin === window.location.origin;
    var isConsole = sameOrigin && (url.pathname === CONSOLE_PREFIX || url.pathname.indexOf(CONSOLE_PREFIX + "/") === 0);
    var keep = isConsole ? PARAMS : sameOrigin ? INTERNAL : null;
    if (keep === null) return;
    var changed = false;
    for (var i = 0; i < names.length; i++) {
      var name = names[i];
      if (keep.indexOf(name) === -1) continue;
      if (url.searchParams.has(name)) continue;
      url.searchParams.set(name, attrib[name]);
      changed = true;
    }
    if (changed) link.setAttribute("href", url.toString());
  }

  function run() {
    var attrib = collect();
    decorate(attrib);
    try {
      var observer = new MutationObserver(function (mutations) {
        for (var m = 0; m < mutations.length; m++) {
          var nodes = mutations[m].addedNodes;
          for (var n = 0; n < nodes.length; n++) {
            var node = nodes[n];
            if (node.nodeType !== 1) continue;
            if (node.tagName === "A" && node.hasAttribute("href")) {
              apply(node, attrib, Object.keys(attrib));
            } else if (node.querySelectorAll) {
              var links = node.querySelectorAll("a[href]");
              for (var i = 0; i < links.length; i++) {
                apply(links[i], attrib, Object.keys(attrib));
              }
            }
          }
        }
      });
      observer.observe(document.documentElement, { childList: true, subtree: true });
    } catch (e) {
      /* Older browsers keep the first pass; nothing else to do. */
    }
  }

  if (document.readyState === "loading") {
    document.addEventListener("DOMContentLoaded", run);
  } else {
    run();
  }
})();
