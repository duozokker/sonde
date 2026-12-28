// Runs in an isolated world: the page can neither see nor change any of this.
() => {
  const SECRET_NAME =
    /passw|passphrase|pwd|2fa|mfa|totp|one.?time|(verif|security|auth).{0,12}code|cvv|cvc|(^|[^a-z])(otp|pin|tan)([^a-z]|$)/i;
  // Remembered, so "show password" toggles do not turn a password into plain text.
  const secrets = new WeakSet();
  let refs = [];

  const squash = (s, max) => {
    const t = (s || "").replace(/\s+/g, " ").trim();
    return t.length > max ? t.slice(0, max - 1) + "…" : t;
  };
  const attr = (el, name) => el.getAttribute(name) || "";

  const isSecret = (el) => {
    if (el.localName !== "input" && el.localName !== "textarea") return false;
    if (secrets.has(el)) return true;
    const hit =
      el.type === "password" ||
      /password|one-time-code|cc-csc/i.test(attr(el, "autocomplete")) ||
      SECRET_NAME.test(`${attr(el, "name")} ${el.id} ${attr(el, "aria-label")} ${attr(el, "placeholder")}`) ||
      // One box per digit of a code.
      (el.maxLength === 1 && el.type !== "hidden");
    if (hit) secrets.add(el);
    return hit;
  };

  const roleOf = (el) => {
    const explicit = attr(el, "role").trim().split(/\s+/)[0];
    if (explicit) return explicit.toLowerCase();
    switch (el.localName) {
      case "a": return "link";
      case "button": case "summary": return "button";
      case "textarea": return "textbox";
      case "select": return el.multiple ? "listbox" : "combobox";
      case "input":
        return {
          checkbox: "checkbox", radio: "radio", range: "slider", number: "spinbutton",
          search: "searchbox", button: "button", submit: "button", reset: "button",
          image: "button", file: "button",
        }[el.type] || "textbox";
    }
    return el.isContentEditable ? "textbox" : "generic";
  };

  const nameOf = (el) => {
    const byId = attr(el, "aria-labelledby").split(/\s+/).filter(Boolean)
      .map((id) => el.getRootNode().getElementById?.(id)?.textContent || "").join(" ");
    const labels = el.labels ? [...el.labels].map((l) => l.innerText).join(" ") : "";
    const isButton = el.localName === "input" && /^(submit|button|reset)$/.test(el.type);
    const isField = /^(input|select|textarea)$/.test(el.localName) || el.isContentEditable;
    return squash(
      byId.trim() || attr(el, "aria-label") || labels.trim() || (isButton && el.value) ||
      (!isField && (el.innerText || el.querySelector("img[alt]")?.alt || el.querySelector("svg title")?.textContent)) ||
      attr(el, "placeholder") || attr(el, "title") || attr(el, "alt") || attr(el, "name"), 120);
  };

  const valueOf = (el) => {
    if (isSecret(el)) return null;
    switch (el.localName) {
      case "input":
        if (/^(checkbox|radio)$/.test(el.type)) return el.checked ? "checked" : "unchecked";
        if (/^(button|submit|reset|image|file|hidden)$/.test(el.type)) return null;
        return el.value.slice(0, 200);
      case "textarea": return el.value.slice(0, 200);
      case "select": return [...el.selectedOptions].map((o) => squash(o.label, 100)).join(", ");
    }
    return el.isContentEditable ? squash(el.innerText, 200) : null;
  };

  const WIDGET = /^(button|link|checkbox|radio|tab|menuitem|menuitemcheckbox|menuitemradio|switch|combobox|textbox|searchbox|option|slider|spinbutton|treeitem)$/;
  const isInteractive = (el) => {
    switch (el.localName) {
      case "a": return el.hasAttribute("href");
      case "button": case "select": case "textarea": case "summary": return true;
      case "input": return el.type !== "hidden";
    }
    return WIDGET.test(attr(el, "role").trim().toLowerCase()) ||
      (el.isContentEditable && !el.parentElement?.isContentEditable) ||
      el.hasAttribute("onclick") || (el.hasAttribute("tabindex") && el.tabIndex >= 0);
  };

  const SKIP = new Set(["script", "style", "noscript", "template", "head", "svg", "canvas", "object", "video", "audio"]);

  // Same-origin only; null for anything else.
  const frameDocument = (el) => {
    try { return el.contentDocument; } catch { return null; }
  };

  const snapshot = (maxElements, maxText) => {
    refs = [];
    const elements = [];
    let text = "";
    let truncated = false;
    const say = (s) => { text += s; };
    const line = () => { if (text && !text.endsWith("\n")) text += "\n"; };

    const children = (el) => {
      if (el.shadowRoot) return el.shadowRoot.childNodes;
      if (el.localName === "slot") {
        const assigned = el.assignedNodes({ flatten: true });
        if (assigned.length) return assigned;
      }
      return el.childNodes;
    };
    const walk = (node, visible) => {
      if (text.length > maxText) { truncated = true; return; }
      if (node.nodeType === 3) {
        if (!visible) return;
        const t = node.data.replace(/\s+/g, " ");
        if (t !== " " || !/\s$/.test(text)) say(text.endsWith("\n") ? t.trimStart() : t);
        return;
      }
      if (node.nodeType !== 1 || SKIP.has(node.localName)) return;
      const el = node;
      if (attr(el, "aria-hidden") === "true") return;
      const style = getComputedStyle(el);
      if (style.display === "none") return;
      // False inside closed <details> and other skipped content.
      if (style.display !== "contents" && !el.checkVisibility()) return;
      visible = style.visibility === "visible";

      const block = !/^(inline|contents)/.test(style.display);
      if (block) line();
      const heading = /^h([1-6])$/.exec(el.localName);
      if (heading) say("#".repeat(+heading[1]) + " ");
      if (el.localName === "li") say("- ");
      if (el.localName === "br") line();
      if (el.localName === "img" && visible && el.alt) say(`[image: ${squash(el.alt, 120)}]`);
      if (el.localName === "iframe") {
        const body = frameDocument(el)?.body;
        if (body) walk(body, true); else say("[embedded frame]");
        line();
        return;
      }

      let leaf = false;
      if (visible && isInteractive(el) && elements.length < maxElements) {
        refs.push(el);
        const item = { ref: `e${refs.length}`, role: roleOf(el), name: nameOf(el), value: valueOf(el) };
        elements.push(item);
        say(`[${item.ref} ${item.role}${item.name ? ` "${item.name}"` : ""}] `);
        leaf = /^(a|button|input|select|textarea|summary)$/.test(el.localName) || el.isContentEditable;
      } else if (/^(input|select|textarea)$/.test(el.localName)) {
        leaf = true;
      }
      if (!leaf) for (const c of children(el)) walk(c, visible);
      if (block) line();
      else if (/^t[dh]$/.test(el.localName)) say(" | ");
    };
    if (document.body) walk(document.body, true);
    text = text.replace(/[ \t]+\n/g, "\n").replace(/\n{3,}/g, "\n\n").trim();
    if (truncated) text = text.slice(0, maxText) + "\n[truncated]";
    return { url: location.href, title: document.title, text, elements };
  };

  const find = (ref) => {
    const el = refs[+ref.slice(1) - 1];
    return el?.isConnected ? el : null;
  };

  // Centre of the element in top-level viewport coordinates.
  const locate = (ref) => {
    const el = find(ref);
    if (!el) return { error: "stale" };
    if (el.disabled) return { error: "disabled" };
    el.scrollIntoView({ block: "center", inline: "center", behavior: "instant" });
    const box = [...el.getClientRects()].find((r) => r.width > 0 && r.height > 0);
    if (!box) return { error: "hidden" };
    let x = box.left + box.width / 2;
    let y = box.top + box.height / 2;
    const hit = el.getRootNode().elementFromPoint(x, y);
    if (!hit) return { error: "hidden" };
    if (!el.contains(hit) && !hit.contains(el) && hit.closest("label")?.control !== el) {
      return { error: "covered" };
    }
    for (let w = el.ownerDocument.defaultView; w !== window; w = w.parent) {
      const frame = w.frameElement;
      const r = frame.getBoundingClientRect();
      x += r.left + frame.clientLeft;
      y += r.top + frame.clientTop;
    }
    return { x, y };
  };

  const changed = (el) => {
    el.dispatchEvent(new Event("input", { bubbles: true, composed: true }));
    el.dispatchEvent(new Event("change", { bubbles: true }));
  };

  // Focus and select the old content. "type" asks for the text to be inserted next.
  const fill = (ref, value) => {
    const el = find(ref);
    if (!el) return { error: "stale" };
    if (el.disabled || el.readOnly) return { error: "disabled" };
    const typed = el.localName === "textarea" ||
      (el.localName === "input" && /^(text|search|url|tel|email|password|number)$/.test(el.type));
    if (!typed && !el.isContentEditable) {
      if (el.localName !== "input" || /^(checkbox|radio|file|button|submit|reset|image|hidden)$/.test(el.type)) {
        return { error: "not_fillable" };
      }
      // Dates, colours and sliders take no typing.
      el.focus();
      el.value = value;
      changed(el);
      return el.value === "" && value !== "" ? { error: "bad_value" } : { done: true };
    }
    el.scrollIntoView({ block: "center", inline: "center", behavior: "instant" });
    el.focus();
    if (el.isContentEditable) {
      const range = el.ownerDocument.createRange();
      range.selectNodeContents(el);
      const selection = el.ownerDocument.defaultView.getSelection();
      selection.removeAllRanges();
      selection.addRange(range);
    } else {
      el.select();
    }
    if (value === "") {
      el.ownerDocument.execCommand("delete");
      return { done: true };
    }
    return { type: true };
  };

  const select = (ref, value) => {
    const el = find(ref);
    if (!el) return { error: "stale" };
    if (el.localName !== "select") return { error: "not_select" };
    if (el.disabled) return { error: "disabled" };
    const options = [...el.options];
    const option = options.find((o) => o.value === value) ||
      options.find((o) => squash(o.label, 1000) === squash(value, 1000));
    if (!option) return { error: "no_option" };
    el.focus();
    option.selected = true;
    changed(el);
    return { done: true };
  };

  // Empty every password and code field, in same-origin frames and shadow trees too.
  const scrub = () => {
    let count = 0;
    const visit = (root) => {
      for (const el of root.querySelectorAll("*")) {
        if (el.shadowRoot) visit(el.shadowRoot);
        if (el.localName === "iframe") {
          const doc = frameDocument(el);
          if (doc) visit(doc);
        } else if (isSecret(el) && el.value) {
          el.value = "";
          changed(el);
          count++;
        }
      }
    };
    visit(document);
    return count;
  };

  // Resolves once the DOM has been still for `still` ms, or after `max` ms.
  const quiet = (still, max) => new Promise((resolve) => {
    let timer;
    const done = () => { observer.disconnect(); clearTimeout(timer); clearTimeout(limit); resolve(true); };
    const observer = new MutationObserver(() => { clearTimeout(timer); timer = setTimeout(done, still); });
    const limit = setTimeout(done, max);
    timer = setTimeout(done, still);
    observer.observe(document, { subtree: true, childList: true, characterData: true });
  });

  const html = () => {
    const d = document.doctype;
    return {
      url: location.href,
      title: document.title,
      html: (d ? `<!DOCTYPE ${d.name}>` : "") + (document.documentElement?.outerHTML || ""),
    };
  };

  return {
    snapshot, locate, fill, select, scrub, quiet, html,
    hasText: (t) => !!document.body?.innerText.includes(t),
    ready: () => document.readyState,
    centre: () => ({ x: innerWidth / 2, y: innerHeight / 2 }),
  };
}
