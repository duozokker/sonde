//! The data commands as typed requests and replies, so the in-process engine and a
//! daemon client are interchangeable.

use sonde_proto::{
    Bytes, CrawlChanges, CrawlItem, CrawlJob, CrawlJobStatus, CrawlRequest, CreateSessionRequest,
    ExtractedPage, MapRequest, MapResponse, PageActionRequest, PageSnapshot, ScrapeRequest,
    ScrapeResponse, SearchRequest, SearchResponse, SessionInfo, SondeResult, SondeRuntime,
    TakeoverRequest, TakeoverTicket, Url, async_trait,
};
use std::time::Duration;

const POLL: Duration = Duration::from_millis(250);
const PAGE_BATCH: usize = 50;

/// `ProxyConfig` serializes redacted: a remote client must send `expose_url()`.
#[derive(Debug, Clone)]
pub enum Operation {
    Search(SearchRequest),
    Email(String),
    Scrape(ScrapeRequest),
    Crawl {
        request: CrawlRequest,
        wait: bool,
        /// Drop each page's content on arrival: the overview shows none of it, and a
        /// large crawl does not fit in memory.
        brief: bool,
    },
    Map(MapRequest),
    SessionCreate(CreateSessionRequest),
    SessionList,
    SessionAct {
        id: String,
        request: PageActionRequest,
        /// Name and content, stored in the session first.
        files: Vec<(String, Bytes)>,
    },
    SessionHandoff(TakeoverRequest),
    SessionClose {
        id: String,
    },
}

#[derive(Debug, Clone)]
pub enum Reply {
    Search(SearchResponse),
    Scrape(Box<ScrapeResponse>),
    /// `items` is empty unless the caller waited.
    Crawl {
        job: CrawlJob,
        items: Vec<CrawlItem>,
        /// Of an incremental crawl that finished.
        changes: Option<CrawlChanges>,
    },
    Map(MapResponse),
    Session(SessionInfo),
    Sessions(Vec<SessionInfo>),
    Snapshot(PageSnapshot),
    Handoff(TakeoverTicket),
}

/// Talks to a running daemon. Supplied by the build that knows its REST routes.
#[async_trait]
pub trait RemoteRunner: Send + Sync {
    async fn run(&self, base: &Url, token: Option<&str>, op: Operation) -> SondeResult<Reply>;
}

pub(crate) fn trim(mut item: CrawlItem, brief: bool) -> CrawlItem {
    if brief && let Some(r) = &mut item.result {
        r.page = ExtractedPage {
            word_count: r.page.word_count,
            ..ExtractedPage::default()
        };
    }
    item
}

pub(crate) fn cursor_of(changes: Option<&CrawlChanges>) -> Option<String> {
    changes.and_then(|c| c.next_cursor.clone())
}

/// Append a page of changes. `false` after the last one.
pub(crate) fn add_changes(all: &mut Option<CrawlChanges>, mut more: CrawlChanges) -> bool {
    if let Some(known) = all.take() {
        let new = std::mem::replace(&mut more.pages, known.pages);
        more.pages.extend(new);
    }
    let left = more.next_cursor.is_some();
    *all = Some(more);
    left
}

pub(crate) async fn run_local(rt: &dyn SondeRuntime, op: Operation) -> SondeResult<Reply> {
    Ok(match op {
        Operation::Search(req) => Reply::Search(rt.search().search(&req).await?),
        Operation::Email(question) => {
            Reply::Search(sonde_sources::email(&question, &*rt.fetcher(), &*rt.egress()).await?)
        }
        Operation::Scrape(req) => Reply::Scrape(Box::new(rt.crawler().scrape(req).await?)),
        Operation::Crawl {
            request,
            wait,
            brief,
        } => {
            let crawler = rt.crawler();
            let incremental = request.incremental;
            let mut job = crawler.start(request).await?;
            let mut items = Vec::new();
            let mut changes = None;
            if wait {
                while !job.status.is_terminal() {
                    tokio::time::sleep(POLL).await;
                    job = crawler.job(&job.id).await?;
                }
                let mut cursor = None;
                loop {
                    let page = crawler
                        .pages(&job.id, cursor.as_deref(), PAGE_BATCH)
                        .await?;
                    let done = page.items.is_empty() || page.next_cursor.is_none();
                    items.extend(page.items.into_iter().map(|i| trim(i, brief)));
                    if done {
                        break;
                    }
                    cursor = page.next_cursor;
                }
                if incremental && job.status == CrawlJobStatus::Completed {
                    loop {
                        let next = cursor_of(changes.as_ref());
                        let more = crawler.changes(&job.id, next.as_deref(), PAGE_BATCH);
                        if !add_changes(&mut changes, more.await?) {
                            break;
                        }
                    }
                }
            }
            Reply::Crawl {
                job,
                items,
                changes,
            }
        }
        Operation::Map(req) => Reply::Map(rt.crawler().map(req).await?),
        Operation::SessionCreate(req) => Reply::Session(rt.browser().create(req).await?),
        Operation::SessionList => Reply::Sessions(rt.browser().list().await?),
        Operation::SessionAct { id, request, files } => {
            for (name, content) in files {
                rt.browser().put_file(&id, &name, content).await?;
            }
            Reply::Snapshot(rt.browser().act(&id, request).await?)
        }
        Operation::SessionHandoff(req) => Reply::Handoff(rt.takeover().request(req).await?),
        Operation::SessionClose { id } => Reply::Session(rt.browser().close(&id).await?),
    })
}
