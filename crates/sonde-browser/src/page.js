// Runs in an isolated world: the page can neither see nor change any of this.
() => {
  const SECRET_NAME =
    /passw|passphrase|pwd|2fa|mfa|totp|one.?time|(verif|security|auth).{0,12}code|cvv|cvc|(^|[^a-z])(otp|pin|tan)([^a-z]|$)/i;
  // Remembered, so "show password" toggles do not turn a password into plain text.
  const secrets = new WeakSet();
  // A ref belongs to its element for good. The server hands out the numbers, so that none is
  // ever used twice in a session. After `computeAriaRef` in Playwright (Apache-2.0).
  const refs = new WeakMap();
  const byRef = new Map();
  // Frames of other origins, which the server reads on its own.
  const frameKeys = new WeakMap();
  const byFrameKey = new Map();
  const FRAME_MARK = "\uE000";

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

  const parentOf = (el) => el.assignedSlot ?? el.parentElement ?? el.getRootNode().host ?? null;

  const isDrawn = (el) => {
    const r = el.getBoundingClientRect();
    return r.width > 0 && r.height > 0 && el.checkVisibility({ visibilityProperty: true });
  };

  // Styled checkboxes and file fields hide the real one behind its label.
  const controlOf = (el) => (el.localName === "label" && el.control) || el;

  const isDisabled = (el) => {
    if (el.matches(":disabled")) return true;
    for (let n = el; n; n = parentOf(n)) if (attr(n, "aria-disabled") === "true") return true;
    return false;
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

  const frameKey = (el) => {
    let key = frameKeys.get(el);
    if (!key) {
      key = `f${byFrameKey.size + 1}`;
      frameKeys.set(el, key);
      byFrameKey.set(key, new WeakRef(el));
    }
    return key;
  };

  const describe = (el, give) => {
    const c = controlOf(el);
    const aria = (name) => ({ true: true, false: false })[attr(c, `aria-${name}`)] ?? null;
    const toggle = c.localName === "input" && /^(checkbox|radio)$/.test(c.type);
    const [word, checked] = toggle ? ["checked", c.checked] :
      ["checked", "pressed", "selected"].map((w) => [w, aria(w)]).find(([, on]) => on !== null) ?? ["", null];
    const expanded = c.localName === "summary" ? !!c.parentElement?.open : aria("expanded");
    const item = {
      ref: give(el), role: roleOf(c), name: nameOf(el), value: valueOf(c),
      disabled: isDisabled(c), checked, expanded,
    };
    const states = [
      item.value && !toggle && `value="${squash(item.value, 200)}"`,
      checked && word,
      expanded !== null && (expanded ? "expanded" : "collapsed"),
      item.disabled && "disabled",
      c.localName === "input" && c.type === "file" && "file",
    ].filter(Boolean);
    return { item, states };
  };

  // The page as readable lines. `give` names the ref of an element; without it the text
  // comes without any marks.
  const outline = (give, maxElements, maxText) => {
    const elements = [];
    let text = "";
    let truncated = false;
    const say = (s) => { text += s.replaceAll(FRAME_MARK, ""); };
    const line = () => { if (text && !text.endsWith("\n")) text += "\n"; };

    const children = (el) => {
      if (el.shadowRoot) return el.shadowRoot.childNodes;
      if (el.localName === "slot") {
        const assigned = el.assignedNodes({ flatten: true });
        if (assigned.length) return assigned;
      }
      return el.childNodes;
    };
    // `inside`: an ancestor already takes the click.
    const walk = (node, visible, inside) => {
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
        const doc = frameDocument(el);
        if (doc?.body) walk(doc.body, true, false);
        else if (give && visible) {
          if (!doc && isDrawn(el)) text += FRAME_MARK + frameKey(el) + FRAME_MARK;
          else say("[embedded frame]");
        }
        line();
        return;
      }

      const field = /^(input|select|textarea)$/.test(el.localName);
      const control = controlOf(el);
      const clickable = isInteractive(el) ||
        // Clickable by script only: all that tells is the cursor.
        (!inside && style.cursor === "pointer" && !/^(html|body)$/.test(el.localName) &&
          control === el && isDrawn(el)) ||
        (control !== el && !isDrawn(control));
      let leaf = field;
      if (give && visible && clickable && elements.length < maxElements) {
        const { item, states } = describe(el, give);
        elements.push(item);
        leaf ||= /^(a|button|summary)$/.test(el.localName) || el.isContentEditable;
        // The text of other elements follows anyway.
        const name = item.name && (leaf || item.name !== squash(el.innerText, 120)) ? [`"${item.name}"`] : [];
        say(`[${[item.ref, item.role, ...name, ...states].join(" ")}] `);
      }
      if (!leaf) for (const c of children(el)) walk(c, visible, inside || clickable);
      if (block) line();
      else if (/^t[dh]$/.test(el.localName)) say(" | ");
    };
    if (document.body) walk(document.body, true, false);
    text = text.replace(/[ \t]+\n/g, "\n").replace(/\n{3,}/g, "\n\n").trim();
    return { text, elements, truncated };
  };

  // New refs count up from `first`.
  const snapshot = (first, maxElements, maxText) => {
    for (const [n, el] of byRef) if (!el.deref()) byRef.delete(n);
    let next = first;
    const give = (el) => {
      if (!refs.has(el)) {
        refs.set(el, next);
        byRef.set(next++, new WeakRef(el));
      }
      return `e${refs.get(el)}`;
    };
    return { url: location.href, title: squash(document.title, 300), ...outline(give, maxElements, maxText), next };
  };

  const plain = (s) => s.replace(/\s+/g, " ").trim().toLowerCase();
  // Finds what a snapshot shows, and text that its marks would interrupt.
  const hasText = (wanted) => [null, () => "e"]
    .some((give) => plain(outline(give, Infinity, Infinity).text).includes(plain(wanted)));

  // Every element, in same-origin frames and shadow trees too.
  function* everything(root) {
    for (const el of root.querySelectorAll("*")) {
      yield el;
      if (el.shadowRoot) yield* everything(el.shadowRoot);
      const doc = el.localName === "iframe" && frameDocument(el);
      if (doc) yield* everything(doc);
    }
  }
  const otherFrames = () => [...everything(document)]
    .filter((el) => el.localName === "iframe" && !frameDocument(el)).map(frameKey);

  const find = (ref) => {
    const el = byRef.get(+ref.slice(1))?.deref();
    // Without a view, its frame is gone.
    return el?.isConnected && el.ownerDocument.defaultView ? el : null;
  };

  // Names only what cannot carry page text: these words end up in error messages.
  const obstacleInfo = (el) => {
    const known = !el.localName.includes("-") && `${el}` !== "[object HTMLUnknownElement]";
    const role = /^(dialog|alertdialog|banner|alert|status|tooltip|menu|listbox|navigation|region|presentation)$/
      .exec(attr(el, "role"))?.[0];
    const within = [];
    for (const [n, held] of byRef) {
      let e = held.deref();
      if (!e?.isConnected || !isDrawn(e)) continue;
      while (e && e !== el) e = parentOf(e);
      if (e && within.push(`e${n}`) === 3) break;
    }
    return { error: "covered", tag: known ? el.localName : "element", role, refs: within };
  };

  // What a click at this point would hit instead of `el`, or null.
  // After `expectHitTarget` in Playwright (Apache-2.0).
  const obstacle = (el, x, y) => {
    const roots = [];
    for (let n = el; n; n = roots.at(-1).host) roots.push(n.getRootNode());
    let hit = null;
    for (let i = roots.length - 1; i >= 0; i--) {
      const inner = roots[i].elementsFromPoint(x, y)[0];
      if (!inner) break;
      hit = inner;
      if (i && inner !== roots[i - 1].host) break;
    }
    if (!hit) return { error: "hidden" };
    const chain = [];
    for (let n = hit; n; n = parentOf(n)) {
      if (n === el || (n.localName === "label" && n.control === el)) return null;
      chain.push(n);
    }
    // The outermost element that does not also contain `el`.
    for (let n = el; n; n = parentOf(n)) {
      const i = chain.indexOf(n);
      if (i >= 0) return obstacleInfo(chain[Math.max(i - 1, 0)]);
    }
    return obstacleInfo(hit);
  };

  // From a point in the document of `el` to the viewport of this window.
  const climb = (el, x, y) => {
    for (;;) {
      const blocked = obstacle(el, x, y);
      if (blocked) return blocked;
      const view = el.ownerDocument.defaultView;
      if (view === window) return { x, y };
      el = view.frameElement;
      ({ x, y } = leaveFrame(el, x, y));
    }
  };
  const leaveFrame = (frame, x, y) => {
    const r = frame.getBoundingClientRect();
    const style = getComputedStyle(frame);
    // Differs from 1 if the frame is scaled.
    const kx = r.width / frame.offsetWidth || 1;
    const ky = r.height / frame.offsetHeight || 1;
    return {
      x: r.left + (frame.clientLeft + parseFloat(style.paddingLeft) + x) * kx,
      y: r.top + (frame.clientTop + parseFloat(style.paddingTop) + y) * ky,
    };
  };

  // Hidden tabs draw no frames, hence the timer. False if it ran out.
  const nextFrame = () => new Promise((resolve) => {
    const timer = setTimeout(resolve, 50, false);
    requestAnimationFrame(() => { clearTimeout(timer); resolve(true); });
  });

  const animationsOf = (el) => {
    const all = [];
    for (let n = el; n; n = parentOf(n)) all.push(...n.getAnimations());
    return all.filter((a) => a.playState === "running");
  };

  // Where to click the element, in viewport coordinates of this window.
  const locate = async (ref) => {
    const el = find(ref);
    if (!el) return { error: "stale" };
    if (isDisabled(controlOf(el))) return { error: "disabled" };
    el.scrollIntoView({ block: "center", inline: "center", behavior: "instant" });
    const measure = () => [...el.getClientRects()].find((r) => r.width > 0 && r.height > 0);
    await nextFrame();
    const before = measure();
    const clock = el.ownerDocument.timeline;
    const time = clock.currentTime;
    const drawn = await nextFrame();
    const box = measure();
    if (!box) return { error: "hidden" };
    const running = animationsOf(el);
    // On a busy machine frames come late, and both measurements can show the same instant
    // of an animation, or one before its start.
    const stopped = !drawn || clock.currentTime === time;
    const waits = (a) => stopped || a.pending || a.currentTime <= 0;
    const ends = running.some((a) => a.effect?.getComputedTiming().endTime < 5000);
    // The clock can also run ahead of what is drawn, so a short animation is waited out.
    const moving = !before || ends || running.some(waits) ||
      ["x", "y", "width", "height"].some((k) => before[k] !== box[k]);
    return { ...climb(el, box.left + box.width / 2, box.top + box.height / 2), moving, ends };
  };

  // The same for a point inside a frame of another origin.
  const locateInFrame = (key, x, y) => {
    const el = byFrameKey.get(key)?.deref();
    if (!el?.isConnected) return { error: "stale" };
    let at = leaveFrame(el, x, y);
    const view = el.ownerDocument.defaultView;
    if (at.x < 0 || at.y < 0 || at.x >= view.innerWidth || at.y >= view.innerHeight) {
      view.scrollBy({
        left: at.x - view.innerWidth / 2, top: at.y - view.innerHeight / 2, behavior: "instant",
      });
      at = leaveFrame(el, x, y);
    }
    return climb(el, at.x, at.y);
  };

  const fileField = (ref) => {
    const el = find(ref);
    if (!el) return null;
    const isFile = (e) => e?.localName === "input" && e.type === "file";
    return isFile(controlOf(el)) ? controlOf(el) : el.querySelector("input[type=file]");
  };
  const checkFiles = (ref, count) => {
    const el = find(ref);
    if (!el) return { error: "stale" };
    const field = fileField(ref);
    if (isDisabled(field ?? el)) return { error: "disabled" };
    if (field && count > 1 && !field.multiple) return { error: "one_file" };
    return { direct: !!field };
  };

  const changed = (el) => {
    el.dispatchEvent(new Event("input", { bubbles: true, composed: true }));
    el.dispatchEvent(new Event("change", { bubbles: true }));
  };

  // Focus and select the old content. "type" asks for the text to be inserted next.
  const fill = (ref, value) => {
    const found = find(ref);
    if (!found) return { error: "stale" };
    const el = controlOf(found);
    if (isDisabled(el) || el.readOnly) return { error: "disabled" };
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
    const found = find(ref);
    if (!found) return { error: "stale" };
    const el = controlOf(found);
    if (el.localName !== "select") return { error: "not_select" };
    if (isDisabled(el)) return { error: "disabled" };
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
    for (const el of everything(document)) {
      if (isSecret(el) && el.value) {
        el.value = "";
        changed(el);
        count++;
      }
    }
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
    snapshot, hasText, otherFrames, locate, locateInFrame, fill, select, fileField, checkFiles,
    scrub, quiet, html,
    unselect: () => getSelection()?.removeAllRanges(),
    frame: (key) => byFrameKey.get(key)?.deref(),
    ready: () => document.readyState,
    centre: () => ({ x: innerWidth / 2, y: innerHeight / 2 }),
  };
}
