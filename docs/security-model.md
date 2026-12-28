# Security model

- Private, loopback, link-local and cloud metadata addresses are refused for HTTP, crawls
  and everything Chromium loads. Names are resolved once and connected to by address.
- What a page says is data. Results for agents are marked `UNTRUSTED`, and tool
  descriptions never contain page text.
- A takeover link works once. While a person drives, the agent can neither act nor watch.
  This protects against an agent that reads along. It cannot protect against one that
  planted its own script in the page beforehand, so hand over only sessions of agents you
  trust with that site.
- Before the agent returns, password and code fields are cleared. A tab where that cannot be
  confirmed is closed, and if even that fails, the session ends.
- `SONDE_API_TOKEN` is one token for everybody. Whoever has it can use every session, profile
  and crawl of the server. Run one server for each group that trusts each other.
- A `connectUrl` opens one session until the next takeover. A live view link shows one session
  and opens nothing else. Treat both as secrets.
- Processes of other users on the same machine can reach a server that runs without
  `SONDE_API_TOKEN`. Set one on shared machines. On macOS they can also use the local port
  through which Chromium reaches the internet, with your proxy if one is set.
- PDF and Office files are converted, and programs of `sonde_execute` run, in processes of
  their own with a time limit and, on Linux, a memory limit.
- A proxy inside your own network is told the address that was checked and not the name, so it
  has to allow `CONNECT` to addresses, on port 80 too.
- Asking what a site is built with, or for a `dns:` signal, sends the site's domain and
  address to Google's public DNS resolver.
- Every session has its own Chromium with its own screen and clipboard. Chromium opens no
  debugging port; only Sonde is connected to it.
- Chromium runs in its sandbox. `SONDE_CHROMIUM_NO_SANDBOX=1` turns that off and is meant
  for tests with your own pages.

Respect the terms and robots rules of the sites you visit. Crawls follow `robots.txt`
unless told otherwise.
