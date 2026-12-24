// Starts the Elm dashboard (elm.js), feeds it live-update notifications, and
// defines <gh-html> (sanitized GitHub Markdown for the review portal).
//
// The server pushes {"type":"live","v":"<fingerprint>"} on /ws/live when
// the database changes. A fingerprint different from the last one seen is
// sent to the `liveUpdate` port, and the app re-fetches the page's data.
// Connection state goes to the `liveStatus` port for the header indicator.
// The last fingerprint survives reconnects, so a reconnect only refreshes
// the page if something changed while the socket was down.
(function () {
  "use strict";

  var MIN_DELAY = 1000;
  var MAX_DELAY = 30000;

  // <gh-html>: GitHub-rendered Markdown (`body_html`) on the review pages.
  // GitHub sanitizes it already; it is parsed again here into an inert
  // document and filtered (allowlisted elements and attributes, http(s),
  // mailto and fragment links only) before it is inserted, and the page's
  // Content-Security-Policy forbids inline scripts besides. Defined before
  // the Elm app starts, so `html` set by Elm always reaches the setter.
  var KEEP = {};
  ("a abbr b blockquote br caption code dd del details div dl dt em h1 h2 h3 h4 h5 h6 hr i img " +
    "input ins kbd li mark ol p pre q rp rt ruby s samp small span strike strong sub summary sup " +
    "table tbody td tfoot th thead tr tt u ul var").split(" ").forEach(function (t) { KEEP[t] = true; });
  var DROP = {};
  ("script style iframe frame frameset object embed svg math template form button textarea select " +
    "option link meta base noscript video audio source track canvas dialog portal").split(" ").forEach(function (t) { DROP[t] = true; });
  var ATTRS = {};
  ("href src alt title width height align colspan rowspan start type checked disabled open class " +
    "lang dir datetime cite").split(" ").forEach(function (a) { ATTRS[a] = true; });
  var HTML_NS = "http://www.w3.org/1999/xhtml";

  function safeUrl(value, isSrc) {
    var v = String(value || "").trim();
    if (/^https?:\/\//i.test(v)) return v;
    if (isSrc) return null;
    if (/^mailto:/i.test(v) || v.charAt(0) === "#") return v;
    // GitHub-relative links (`/owner/repo/issues/1`).
    if (/^\/[^\/\\]/.test(v)) return "https://github.com" + v;
    return null;
  }

  function cleanElement(el, tag) {
    Array.prototype.slice.call(el.attributes).forEach(function (attr) {
      var name = attr.name.toLowerCase();
      if (!ATTRS[name]) {
        el.removeAttribute(attr.name);
      } else if (name === "href" || name === "src" || name === "cite") {
        var url = safeUrl(attr.value, name === "src");
        if (url === null) el.removeAttribute(attr.name);
        else el.setAttribute(name, url);
      }
    });
    if (tag === "a" && /^https?:/i.test(el.getAttribute("href") || "")) {
      el.setAttribute("target", "_blank");
      el.setAttribute("rel", "noopener noreferrer");
    }
    if (tag === "img") {
      el.setAttribute("loading", "lazy");
      el.setAttribute("referrerpolicy", "no-referrer");
    }
    if (tag === "input") el.setAttribute("disabled", "");
  }

  function clean(parent) {
    var node = parent.firstChild;
    while (node) {
      var next = node.nextSibling;
      if (node.nodeType === 1) {
        var tag = node.localName;
        var checkbox = tag !== "input" || (node.getAttribute("type") || "").toLowerCase() === "checkbox";
        if (node.namespaceURI === HTML_NS && KEEP[tag] && checkbox) {
          cleanElement(node, tag);
          clean(node);
        } else if (DROP[tag] || node.namespaceURI !== HTML_NS || tag === "input") {
          parent.removeChild(node);
        } else {
          // Unknown wrappers (GitHub's custom elements): keep the content.
          clean(node);
          while (node.firstChild) parent.insertBefore(node.firstChild, node);
          parent.removeChild(node);
        }
      } else if (node.nodeType !== 3) {
        parent.removeChild(node);
      }
      node = next;
    }
  }

  if (window.customElements && window.DOMParser && !window.customElements.get("gh-html")) {
    window.customElements.define("gh-html", class extends HTMLElement {
      set html(value) {
        this._html = value == null ? "" : String(value);
        if (this.isConnected) this.render();
      }
      get html() {
        return this._html || "";
      }
      connectedCallback() {
        if (Object.prototype.hasOwnProperty.call(this, "html")) {
          var v = this.html;
          delete this.html;
          this.html = v;
        }
        this.render();
      }
      render() {
        if (this._shown === this.html) return;
        this._shown = this.html;
        var doc = new DOMParser().parseFromString(this.html, "text/html");
        clean(doc.body);
        this.replaceChildren.apply(this, Array.prototype.slice.call(doc.body.childNodes));
      }
    });
  }

  var app = window.Elm.Main.init({ flags: { now: Date.now() } });

  var lastVersion = null;
  var delay = MIN_DELAY;
  var socket = null;
  var retryTimer = null;

  function send(port, value) {
    if (app.ports && app.ports[port]) app.ports[port].send(value);
  }

  function setState(state, label) {
    send("liveStatus", { state: state, label: label });
  }

  function scheduleReconnect() {
    if (retryTimer !== null) return;
    var seconds = Math.round(delay / 1000);
    setState("offline", "offline, retrying in " + seconds + "s");
    retryTimer = window.setTimeout(function () {
      retryTimer = null;
      connect();
    }, delay);
    delay = Math.min(delay * 2, MAX_DELAY);
  }

  function onMessage(event) {
    var msg;
    try {
      msg = JSON.parse(event.data);
    } catch (_) {
      return;
    }
    if (!msg || msg.type !== "live" || typeof msg.v !== "string") return;
    if (lastVersion !== null && msg.v !== lastVersion) send("liveUpdate", msg.v);
    lastVersion = msg.v;
  }

  function connect() {
    if (!("WebSocket" in window)) {
      setState("offline", "unsupported; data refreshes every minute");
      return;
    }
    setState("connecting", "connecting");
    var scheme = window.location.protocol === "https:" ? "wss:" : "ws:";
    try {
      socket = new WebSocket(scheme + "//" + window.location.host + "/ws/live");
    } catch (_) {
      scheduleReconnect();
      return;
    }
    socket.addEventListener("open", function () {
      delay = MIN_DELAY;
      setState("live", "live");
    });
    socket.addEventListener("message", onMessage);
    socket.addEventListener("close", function () {
      socket = null;
      scheduleReconnect();
    });
  }

  // Reconnect immediately when the tab becomes visible again after an outage.
  document.addEventListener("visibilitychange", function () {
    if (document.visibilityState === "visible" && socket === null && retryTimer !== null) {
      window.clearTimeout(retryTimer);
      retryTimer = null;
      delay = MIN_DELAY;
      connect();
    }
  });

  connect();
})();
