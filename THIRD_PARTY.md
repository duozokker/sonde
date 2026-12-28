# Third-party work

Logic ported to Rust from other projects. Crates.io dependencies carry their own licences.

| Project | Licence and copyright | What Sonde took |
|---|---|---|
| [Wappalyzer 6.10.54](https://www.npmjs.com/package/wappalyzer/v/6.10.54) | MIT, Copyright 2008 Wappalyzer | The technology rules in `crates/sonde-sources/data/tech.jsonl`, converted by `refresh-tech.py`. This is the last MIT release; later ones and their forks (webappanalyzer, HTTPArchive, the data in wappalyzergo) are GPL-3.0 and not used |
| [wappalyzergo](https://github.com/projectdiscovery/wappalyzergo) | MIT, Copyright 2021 ProjectDiscovery, Inc. | The idea of running only rules whose literal text occurs, in `tech.rs`. Code only, not its data |
