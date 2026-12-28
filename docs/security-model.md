# Security model

- Private, loopback, link-local and cloud metadata addresses are refused for HTTP, crawls
  and everything Chromium loads. Names are resolved once and connected to by address.
- What a page says is data. Results for agents are marked `UNTRUSTED`, and tool
  descriptions never contain page text.
- A takeover link works once. While a person drives, the agent can neither act nor watch.
  This protects against an agent that reads along. It cannot protect against one that
  planted its own script in the page beforehand, so hand over only sessions of agents you
  trust with that site.
- Processes of other users on the same machine can reach a server that runs without
  `SONDE_API_TOKEN`. Set one on shared machines.
- PDF and Office files are converted in a separate process with a time limit and,
  on Linux, a memory limit.
- Asking what a site is built with, or for a `dns:` signal, sends the site's domain and
  address to Google's public DNS resolver.
- Every session has its own Chromium with its own screen and clipboard. Chromium opens no
  debugging port; only Sonde is connected to it.
- Chromium runs in its sandbox. `SONDE_CHROMIUM_NO_SANDBOX=1` turns that off and is meant
  for tests with your own pages.

Respect the terms and robots rules of the sites you visit. Crawls follow `robots.txt`
unless told otherwise.
