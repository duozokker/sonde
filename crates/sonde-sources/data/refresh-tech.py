#!/usr/bin/env python3
"""Rebuild tech.jsonl from the last MIT release of Wappalyzer plus tech-own.json.

Add or correct a technology in tech-own.json (Wappalyzer's format; same name replaces),
then run this file. Newer community rule sets are GPL and must not be used here.
"""
import hashlib, io, itertools, json, pathlib, re, tarfile, urllib.request

URL = "https://registry.npmjs.org/wappalyzer/-/wappalyzer-6.10.54.tgz"
SHA256 = "998a9f423760ac45344043e61f7669b1147ee6277a9ae0bd1de1880423b21d06"
HERE = pathlib.Path(__file__).parent
COMPOUND = re.compile(r"""([a-zA-Z][\w-]*|\*)?((?:[#.][\w-]+|\[[^\]]+\])*)""")
PART = re.compile(r"""([#.])([\w-]+)|\[\s*([\w:-]+)\s*(?:([*^$~|]?=)\s*(?:'([^']*)'|"([^"]*)"|([^\]]*?)))?\s*\]""")
TOP_COMMA = re.compile(r""",(?=(?:[^'"]|'[^']*'|"[^"]*")*$)""")
UNSUPPORTED = re.compile(r"\(\?[=!<]|\\[1-9]")
dropped = []


def many(value):
    return value if isinstance(value, list) else [value]


def usable(patterns):
    """Rust's regex has no lookaround, no backreferences and no `-` inside a class."""
    patterns = [p.replace(r"[\w-.]", r"[\w.-]") for p in patterns]
    good = [p for p in patterns if not UNSUPPORTED.search(p.split("\\;")[0])]
    dropped.extend(p for p in patterns if p not in good)
    return good


def attribute(name, op, value):
    v = re.escape(value)
    start, end = "[\"']?", "[^\"'>]*"
    if op is None:
        return rf"\s{name}\b"
    return rf"\s{name}\s*=\s*" + {
        "=": start + v + "[\"'\\s>]",
        "^=": start + v,
        "*=": start + end + v,
        "$=": start + end + v + "[\"'\\s>]",
        "~=": start + "(?:[^\"'>]*\\s)?" + v + "[\"'\\s>]",
        "|=": start + v,
    }[op]


def element(selector):
    """A compound CSS selector as (tag, conditions), or None if it needs a real DOM."""
    m = COMPOUND.fullmatch(selector.strip())
    if not m or not (m[1] or m[2]):
        return None
    conditions = []
    for kind, word, name, op, a, b, c in PART.findall(m[2]):
        if kind:
            conditions.append(attribute("id" if kind == "#" else "class", "~=", word))
        else:
            conditions.append(attribute(name, op or None, a or b or c))
    tag = m[1] if m[1] and m[1] != "*" else "[a-z][\\w-]*"
    return tag, conditions


def dom(rules):
    """Selectors as patterns on the HTML, so that matching needs no DOM."""
    out = []
    pairs = [(s, {}) for s in many(rules)] if not isinstance(rules, dict) else rules.items()
    for selectors, wants in pairs:
        if isinstance(wants, str):
            wants = {}
        for selector in TOP_COMMA.split(selectors):
            found = element(selector)
            if not found or (wants and not {"exists", "attributes", "text"} & set(wants)):
                dropped.append(selector)
                continue
            tag, conditions = found
            tail = ""
            for name, pattern in wants.get("attributes", {}).items():
                body, *rest = pattern.split("\\;")
                tail = "".join("\\;" + r for r in rest)
                same = [c for c in conditions if c.startswith(rf"\s{name}\s*=")]
                if not body:
                    conditions += [] if same else [attribute(name, None, "")]
                    continue
                # A pattern says more than the selector's own condition on the attribute.
                conditions = [c for c in conditions if c not in same]
                lead = "" if body.startswith("^") else "[^\"'>]*"
                value = "(?:" + body.lstrip("^").rstrip("$") + ")"
                conditions.append(rf"\s{name}\s*=\s*[\"']" + lead + value)
            text = wants.get("text")
            if not conditions and not text and "-" not in tag:
                dropped.append(selector)
                continue
            orders = itertools.permutations(conditions) if len(conditions) < 3 else [conditions]
            body = "|".join("[^>]*".join(o) for o in orders)
            pattern = f"<{tag}[^>]*(?:{body})" if conditions else f"<{tag}\\b"
            if text:
                body, *rest = text.split("\\;")
                tail = "".join("\\;" + r for r in rest)
                pattern += "[^>]*>[^<]*" + body.lstrip("^").rstrip("$")
            out.append(pattern + tail)
    return out


def slim(name, t):
    out = {"name": name, "cats": t.get("cats", [])}
    lists = {
        "html": many(t.get("html", [])) + dom(t.get("dom", [])),
        "src": many(t.get("scriptSrc", [])),
        "script": many(t.get("scripts", [])),
        "url": many(t.get("url", [])),
    }
    for key, patterns in lists.items():
        if patterns := usable(patterns):
            out[key] = patterns
    for key in ("headers", "cookies", "meta", "dns"):
        rules = {k: usable(many(v)) for k, v in t.get(key, {}).items()}
        if rules := {k: v for k, v in rules.items() if v}:
            out[key] = rules
    for key in ("implies", "requires", "excludes"):
        if key in t:
            out[key] = many(t[key])
    return out


def main():
    raw = urllib.request.urlopen(URL, timeout=60).read()
    assert hashlib.sha256(raw).hexdigest() == SHA256, "the download is not the pinned release"
    techs, categories = {}, {}
    with tarfile.open(fileobj=io.BytesIO(raw)) as tar:
        for member in sorted(tar.getnames()):
            if "/technologies/" in member and member.endswith(".json"):
                techs |= json.load(tar.extractfile(member))
            elif member.endswith("/categories.json"):
                categories = {k: v["name"] for k, v in json.load(tar.extractfile(member)).items()}
    techs |= json.loads((HERE / "tech-own.json").read_text())
    rows = [slim(name, t) for name, t in sorted(techs.items())]
    implied = {i.split("\\;")[0] for r in rows for i in r.get("implies", [])}
    rows = [r for r in rows if len(r.keys() - {"implies", "requires", "excludes"}) > 2 or r["name"] in implied]
    lines = [json.dumps(v, ensure_ascii=False, separators=(",", ":")) for v in [categories, *rows]]
    (HERE / "tech.jsonl").write_text("\n".join(lines) + "\n")
    print(f"{len(rows)} technologies, {len(dropped)} rules dropped")


if __name__ == "__main__":
    main()
