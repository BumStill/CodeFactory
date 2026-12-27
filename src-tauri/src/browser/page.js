// SPDX-License-Identifier: Apache-2.0
//
// Page-side script: everything CodeFactory needs to do *inside* a web page.
//
// This file is the shared asset between the two browser backends. The local
// Chromium driver injects it over CDP `Runtime.evaluate`; the planned browser
// extension will load the same file as a content script. Keeping the page-side
// logic here — rather than in Playwright selectors or Rust — is what makes the
// extension backend cheap to add later instead of a second implementation.
//
// Constraints that shape the code:
//   * No imports, no bundler. It is injected as one expression.
//   * Idempotent. Injected again into the same page, it must not reset refs.
//   * Visibility is judged from computed style only, never from layout boxes:
//     an extension content script may run before layout settles, and it keeps
//     the logic testable in jsdom, which reports zero for every box.

(() => {
  const NS = "__codefactory_page";
  if (window[NS]) return window[NS].version;

  // Roughly a long article. Past this the model gains little and pays a lot.
  const MAX_CHARS = 40000;
  const REF_ATTR = "data-cf-ref";
  // Chrome removed from the readable body: navigation and boilerplate that
  // costs context without carrying the page's actual content.
  const STRIP = "script,style,noscript,template,svg,iframe,nav,aside,footer,header,form";

  let refSeq = 0;

  function refFor(el) {
    let ref = el.getAttribute(REF_ATTR);
    if (!ref) {
      ref = "ref_" + ++refSeq;
      el.setAttribute(REF_ATTR, ref);
    }
    return ref;
  }

  function visible(el) {
    if (!el || el.nodeType !== 1) return false;
    if (el.hasAttribute("hidden") || el.getAttribute("aria-hidden") === "true") return false;
    const style = window.getComputedStyle(el);
    if (!style) return true;
    return style.display !== "none" && style.visibility !== "hidden";
  }

  // A search hit or a candidate root can sit inside a hidden ancestor
  // even when the node itself has a visible computed style.
  function readableBranch(el) {
    for (let node = el; node; node = node.parentElement) {
      if (node.matches(STRIP) || !visible(node)) return false;
    }
    return true;
  }

  /** Select the same visible roots for reading and search. */
  function contentRoots() {
    // Score visible text only. Share the count across nested candidates so a
    // large page does not require rendering every subtree once per ancestor.
    const sizes = new WeakMap();
    function size(node) {
      if (node.nodeType === 3) return node.nodeValue.trim().length;
      if (node.nodeType !== 1) return 0;
      if (sizes.has(node)) return sizes.get(node);
      let count = 0;
      if (visible(node) && !node.matches(STRIP)) {
        for (const child of node.childNodes) count += size(child);
      }
      sizes.set(node, count);
      return count;
    }

    // A selector list visits each element only once, in document order.
    // Keep the existing preference for a long article. For short receipts
    // retain disjoint sections without picking up a surrounding banner.
    const roots = [];
    for (const el of document.querySelectorAll("article,main,[role='main']")) {
      if (!readableBranch(el) || !size(el)) continue;
      if (el.matches("article") && size(el) > 200) return [el];
      if (!roots.length || !roots[roots.length - 1].contains(el)) roots.push(el);
    }
    if (roots.length) return roots;

    let best = document.body;
    let bestScore = 0;
    for (const el of document.querySelectorAll("div,section")) {
      if (!readableBranch(el)) continue;
      const score = size(el) / (1 + el.querySelectorAll("div,section").length);
      if (score > bestScore) {
        bestScore = score;
        best = el;
      }
    }
    return [best];
  }

  function inlineNode(node, plain) {
    if (node.nodeType === 3) return node.nodeValue;
    if (node.nodeType !== 1 || !visible(node) || node.matches(STRIP)) return "";
    const tag = node.tagName.toLowerCase();
    if (tag === "br") return "\n";
    const link = tag === "a" && node.getAttribute("href");
    const text = inlineText(node, plain || !!link || tag === "code");
    if (plain) return text;
    if (link) return text.trim() ? "[" + text.trim() + "](" + link + ")" : "";
    if (tag === "code") return text.trim() ? "`" + text.trim() + "`" : "";
    return text;
  }

  function inlineText(el, plain = false) {
    let out = "";
    for (const node of el.childNodes) out += inlineNode(node, plain);
    return plain ? out : out.replace(/[ \t ]+/g, " ");
  }

  function toMarkdown(root) {
    const blocks = [];

    function walk(el) {
      if (!visible(el)) return;
      const tag = el.tagName ? el.tagName.toLowerCase() : "";
      if (!tag || el.matches(STRIP)) return;

      if (/^h[1-6]$/.test(tag)) {
        const text = inlineText(el).trim();
        if (text) blocks.push("#".repeat(Number(tag[1])) + " " + text);
        return;
      }
      if (tag === "pre") {
        const code = inlineText(el, true).replace(/\s+$/, "");
        if (code.trim()) blocks.push("```\n" + code + "\n```");
        return;
      }
      if (tag === "li") {
        const text = inlineText(el).trim();
        if (text) blocks.push("- " + text);
        return;
      }
      if (tag === "blockquote") {
        const text = inlineText(el).trim();
        if (text) blocks.push("> " + text.replace(/\n/g, "\n> "));
        return;
      }
      if (tag === "p") {
        const text = inlineText(el).trim();
        if (text) blocks.push(text);
        return;
      }
      // Direct text nodes and standalone links have no paragraph wrapper.
      // Flush each run once at a block boundary, preserving the surrounding text.
      let pending = "";
      function flush() {
        const text = pending.replace(/[ \t ]+/g, " ").trim();
        if (text) blocks.push(text);
        pending = "";
      }
      for (const child of el.childNodes) {
        if (child.nodeType === 3) {
          pending += child.nodeValue;
        } else if (child.nodeType === 1 && visible(child) && !child.matches(STRIP)) {
          if (child.matches("a,abbr,b,br,code,em,i,mark,s,small,span,strong,sub,sup,time,u")) {
            pending += inlineNode(child, false);
          } else {
            flush();
            walk(child);
          }
        }
      }
      flush();
    }

    walk(root);
    return blocks.join("\n\n").replace(/\n{3,}/g, "\n\n").trim();
  }

  function readable() {
    const full = contentRoots().map(toMarkdown).filter(Boolean).join("\n\n");
    const truncated = full.length > MAX_CHARS;
    return {
      url: location.href,
      title: (document.title || "").trim(),
      markdown: truncated ? full.slice(0, MAX_CHARS) : full,
      truncated,
    };
  }

  /**
   * Case-insensitive search over the readable text. Returns snippets with an
   * element ref, so the agent can act on a hit without first pulling the whole
   * page into context — the point of having `find` at all.
   */
  function find(query, limit) {
    const needle = String(query || "").toLowerCase();
    const cap = Math.max(1, Math.min(Number(limit) || 10, 50));
    if (!needle) return [];

    const hits = [];
    for (const root of contentRoots()) {
      if (hits.length >= cap) break;
      const walker = document.createTreeWalker(root, NodeFilter.SHOW_TEXT, null);
      let node;
      while ((node = walker.nextNode()) && hits.length < cap) {
        const text = node.nodeValue || "";
        const at = text.toLowerCase().indexOf(needle);
        if (at === -1) continue;
        const holder = node.parentElement;
        if (!holder || !readableBranch(holder)) continue;
        const from = Math.max(0, at - 80);
        const to = Math.min(text.length, at + needle.length + 80);
        hits.push({
          ref: refFor(holder),
          snippet:
            (from > 0 ? "…" : "") +
            text.slice(from, to).replace(/\s+/g, " ").trim() +
            (to < text.length ? "…" : ""),
        });
      }
    }
    return hits;
  }

  const INTERACTIVE =
    "a[href],button,input,select,textarea,[role='button'],[role='link'],[contenteditable='true']";

  /** Interactive elements only — the parts of the page an action can target. */
  function snapshot(limit) {
    const cap = Math.max(1, Math.min(Number(limit) || 100, 300));
    const out = [];
    for (const el of document.querySelectorAll(INTERACTIVE)) {
      if (out.length >= cap) break;
      if (!visible(el)) continue;
      const tag = el.tagName.toLowerCase();
      const role = el.getAttribute("role") || tag;
      const name =
        el.getAttribute("aria-label") ||
        (el.getAttribute("placeholder") || "") ||
        (el.value && tag === "input" ? String(el.value) : "") ||
        (el.textContent || "").replace(/\s+/g, " ").trim();
      out.push({
        ref: refFor(el),
        role,
        name: name.slice(0, 120),
        disabled: Boolean(el.disabled),
      });
    }
    return out;
  }

  // Compare attributes rather than building a selector: a ref reaches this
  // function as data, and concatenating it into a selector would let ']' or a
  // quote escape the attribute test and match arbitrary elements.
  function byRef(ref) {
    const wanted = String(ref);
    for (const el of document.querySelectorAll("[" + REF_ATTR + "]")) {
      if (el.getAttribute(REF_ATTR) === wanted) return el;
    }
    return null;
  }

  window[NS] = { version: 1, readable, find, snapshot, byRef, refAttr: REF_ATTR };
  return 1;
})();
