//! Answers whether a site shows a product: its first page, then the few that may tell.

use crate::{
    Inner,
    politeness::Slot,
    scrape::{Known, Scraped, Validators, millis},
};
use futures_util::{
    StreamExt as _,
    future::{join_all, ready},
    stream,
};
use sonde_proto::{
    Answer, ErrorCode, ExtractFormat, ExtractedPage, FetchRequest, ScrapeOptions, ScrapeRequest,
    ScrapeResponse, Signal, SignalAnswer, SondeError, SondeResult, Url,
};
use sonde_sources::{
    logo::Logo,
    signals::{Hit, Matcher, Page, likely, mute_images},
    tech,
};
use std::{collections::HashSet, pin::pin, time::Duration};
use tokio::{task::spawn_blocking, time::Instant};

/// Pages read after the first one while a signal is still open.
const MORE_PAGES: usize = 9;
const PAGES_AT_ONCE: usize = 3;
/// A first page with fewer words shows its content in images or by scripts.
const FEW_WORDS: usize = 30;
/// Pictures compared with a logo per site.
const MAX_PICTURES: usize = 60;
const MAX_PICTURE: usize = 4 * 1024 * 1024;
const PICTURES_AT_ONCE: usize = 4;
const MAX_MUTE_IMAGES: usize = 10;

pub(crate) fn matchers(signals: &[Signal]) -> SondeResult<Vec<Matcher>> {
    signals.iter().map(Matcher::new).collect()
}

/// What one page says, `whole` being all of it.
pub(crate) fn on_page(
    signals: &[Signal],
    whole: &ExtractedPage,
    url: &Url,
) -> SondeResult<Vec<SignalAnswer>> {
    let body = whole.text.as_deref().unwrap_or_default();
    let about = [&whole.title, &whole.description].map(|t| t.as_deref().unwrap_or_default());
    let page = Page {
        url,
        text: &format!("{body}\n{}\n{}", about[0], about[1]),
        html: whole.raw_html.as_deref().unwrap_or_default(),
    };
    let has = |tag: &str| page.html.contains(tag) || page.html.contains(&tag.to_uppercase());
    let gap = if body.split_whitespace().nth(FEW_WORDS).is_none() {
        Some("the page has hardly any text")
    } else if has("<script") && !has("</a>") {
        Some("the page has no links without scripts")
    } else {
        None
    };
    let answers = signals.iter().map(|signal| {
        let mut answer = SignalAnswer {
            name: signal.name.clone(),
            pages: 1,
            ..SignalAnswer::default()
        };
        if let Some(hit) = Matcher::new(signal)?.find(&page) {
            yes(&mut answer, url, hit);
        } else if let Some(gap) = gap {
            answer.reason = Some(gap.into());
        } else {
            answer.answer = Answer::No;
            answer.mute_images = mute_images(&page);
            answer.mute_images.truncate(MAX_MUTE_IMAGES);
        }
        Ok(answer)
    });
    answers.collect()
}

fn yes(answer: &mut SignalAnswer, url: &Url, hit: Hit) {
    *answer = SignalAnswer {
        name: std::mem::take(&mut answer.name),
        answer: Answer::Yes,
        url: Some(url.to_string()),
        place: Some(hit.place.to_owned()),
        snippet: Some(hit.snippet),
        pages: answer.pages,
        ..SignalAnswer::default()
    };
}

/// The site could not be read, which is no "no".
pub(crate) fn unanswered(url: &Url, signals: &[Signal], error: &SondeError) -> Scraped {
    let answer = |signal: &Signal| SignalAnswer {
        name: signal.name.clone(),
        reason: Some(error.message.clone()),
        ..SignalAnswer::default()
    };
    Scraped {
        response: ScrapeResponse {
            page: ExtractedPage {
                url: url.to_string(),
                final_url: url.to_string(),
                signals: signals.iter().map(answer).collect(),
                ..ExtractedPage::default()
            },
            status: 0,
            challenge: Default::default(),
            rendered: false,
            elapsed_ms: 0,
        },
        body: sonde_proto::Bytes::new(),
        links: Vec::new(),
        final_url: url.clone(),
        validators: Validators::default(),
    }
}

/// Why this response is not the page. One that only hints at scripts was still read when
/// it has text.
fn refusal(got: &ScrapeResponse) -> Option<String> {
    let thin = got.page.signals.iter().any(|a| a.reason.is_some());
    if got.challenge.is_wall() || got.challenge.is_blocked() && thin {
        Some(got.challenge.to_error().message)
    } else {
        (!(200..300).contains(&got.status)).then(|| format!("the site answered {}", got.status))
    }
}

fn unclear(answer: &mut SignalAnswer, reason: String) {
    if answer.answer != Answer::Yes {
        answer.answer = Answer::Unclear;
        answer.reason.get_or_insert(reason);
        answer.mute_images.clear();
    }
}

/// Add what another page of the same site says.
fn merge(known: &mut SignalAnswer, more: SignalAnswer) {
    let pages = known.pages + more.pages;
    if more.answer == Answer::Yes && known.answer != Answer::Yes {
        *known = more;
    } else if known.answer == Answer::No {
        for image in more.mute_images {
            if known.mute_images.len() < MAX_MUTE_IMAGES && !known.mute_images.contains(&image) {
                known.mute_images.push(image);
            }
        }
    }
    known.pages = pages;
}

impl Inner {
    /// Scrape the page and answer its signals, with more pages of the site if need be.
    pub(crate) async fn look(
        &self,
        req: ScrapeRequest,
        known: Option<Known>,
        slot: Slot,
        delay: Duration,
        allowed: impl Fn(&Url) -> bool,
    ) -> SondeResult<Scraped> {
        let options = req.options.clone();
        let compiled = matchers(&options.signals)?;
        // By name, as the answers are.
        let logos: Vec<(&str, &Url)> = options
            .signals
            .iter()
            .zip(&compiled)
            .flat_map(|(s, m)| m.logos.iter().map(|l| (s.name.as_str(), l)))
            .collect();
        let mut req = req;
        req.options.images |= !logos.is_empty();
        let mut first = self.pipeline.scrape(req.clone(), true, known, slot).await?;
        // Directories keep dead links to sites that are still there.
        let mut home = first.final_url.clone();
        home.set_path("/");
        home.set_query(None);
        if matches!(first.response.status, 404 | 410) && home != first.final_url && allowed(&home) {
            let host = home.host_str().unwrap_or_default().to_owned();
            let slot = self.limiter.wait(&host, delay, &self.pipeline.slots).await;
            req.url = home;
            if let Ok(found) = self.pipeline.scrape(req, true, None, slot).await {
                first = found;
            }
        }
        let mut pictures: Vec<(Url, String)> = Vec::new();
        let mut keep = |page: &Url, found: Vec<String>| {
            let new = found
                .into_iter()
                .filter(|u| !logos.is_empty() && !u.contains(".svg"));
            pictures.extend(new.map(|picture| (page.clone(), picture)));
        };
        keep(&first.final_url, first.response.page.images.clone());
        if !options.images {
            first.response.page.images.clear();
        }
        let refused = refusal(&first.response);
        let answers = &mut first.response.page.signals;
        if let Some(reason) = refused {
            for answer in answers {
                answer.reason = None;
                unclear(answer, reason.clone());
            }
            return Ok(first);
        }
        let site = first.final_url.clone();
        let host = site.host_str().unwrap_or_default().to_owned();
        let open = |answers: &[SignalAnswer]| -> Vec<Signal> {
            let is_open = |s: &&Signal| {
                answers
                    .iter()
                    .any(|a| a.name == s.name && a.answer != Answer::Yes)
            };
            options.signals.iter().filter(is_open).cloned().collect()
        };
        let asked = matchers(&open(answers)).unwrap_or_default();
        if asked.iter().any(Matcher::wants_dns) {
            let records = tech::dns(&site, &*self.pipeline.fetcher).await;
            for (matcher, signal) in asked.iter().zip(open(answers)) {
                if let Some(hit) = matcher.find_dns(&records)
                    && let Some(answer) = answers.iter_mut().find(|a| a.name == signal.name)
                {
                    yes(answer, &site, hit);
                }
            }
        }
        let next = likely(
            &first.links,
            &site,
            &asked.iter().collect::<Vec<_>>(),
            3 * MORE_PAGES,
        );
        let next: Vec<Url> = next.into_iter().filter(allowed).take(MORE_PAGES).collect();
        // One slow site must not hold up a list: all further pages share one timeout.
        let deadline = Instant::now() + Duration::from_millis(options.timeout_ms);
        for pages in next.chunks(PAGES_AT_ONCE) {
            let signals = open(answers);
            if signals.is_empty() {
                break;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left < Duration::from_millis(500) {
                answers
                    .iter_mut()
                    .for_each(|a| unclear(a, "the site is too slow".into()));
                break;
            }
            let mut wanted = ScrapeOptions {
                signals,
                tech: false,
                images: !logos.is_empty(),
                contacts: false,
                attributes: Vec::new(),
                timeout_ms: millis(left),
                ..options.clone()
            };
            wanted.extract.formats = vec![ExtractFormat::Metadata];
            let loads = pages
                .iter()
                .map(|page| self.page(page, &wanted, &host, delay));
            for loaded in join_all(loads).await {
                let trouble = match loaded {
                    // The site links to a page it no longer has.
                    Ok(got) if matches!(got.response.status, 404 | 410) => continue,
                    Ok(got) => match refusal(&got.response) {
                        Some(reason) => reason,
                        None => {
                            keep(&got.final_url, got.response.page.images);
                            for more in got.response.page.signals {
                                if let Some(a) = answers.iter_mut().find(|a| a.name == more.name) {
                                    merge(a, more);
                                }
                            }
                            continue;
                        }
                    },
                    Err(e) => e.message,
                };
                answers.iter_mut().for_each(|a| unclear(a, trouble.clone()));
            }
        }
        for (name, logo) in logos {
            if let Some(answer) = answers
                .iter_mut()
                .find(|a| a.name == name && a.answer != Answer::Yes)
            {
                match self.logo(logo).await {
                    Some(logo) => {
                        if let Some((page, picture)) = self.shown(&logo, &pictures).await {
                            yes(
                                answer,
                                &page,
                                Hit {
                                    place: "logo",
                                    snippet: picture,
                                },
                            );
                        }
                    }
                    None => unclear(answer, "the logo to compare with cannot be read".into()),
                }
            }
        }
        Ok(first)
    }

    /// One more page, with a second try when the first failed by chance.
    async fn page(
        &self,
        url: &Url,
        options: &ScrapeOptions,
        host: &str,
        delay: Duration,
    ) -> SondeResult<Scraped> {
        let load = async || {
            let mut request = ScrapeRequest::new(url.clone());
            request.options = options.clone();
            let slot = self.limiter.wait(host, delay, &self.pipeline.slots).await;
            self.pipeline.scrape(request, false, None, slot).await
        };
        match load().await {
            Err(e) if e.is_retryable() && e.code != ErrorCode::RateLimited => load().await,
            loaded => loaded,
        }
    }

    /// The picture to look for, loaded once.
    async fn logo(&self, url: &Url) -> Option<Logo> {
        if let Some(known) = self.logos.get(url.as_str()) {
            return Some(known.clone());
        }
        let logo = self.picture(url.clone()).await?;
        self.logos.insert(url.to_string(), logo.clone());
        Some(logo)
    }

    async fn picture(&self, url: Url) -> Option<Logo> {
        self.pipeline.check_url(&url).ok()?;
        let mut request = FetchRequest::new(url);
        request.timeout_ms = 10_000;
        request.max_bytes = MAX_PICTURE;
        let got = self.pipeline.fetcher.fetch(request).await.ok()?;
        spawn_blocking(move || Logo::of(&got.body)).await.ok()?
    }

    /// The first of the site's pictures that is this logo, and its page.
    async fn shown(&self, logo: &Logo, pictures: &[(Url, String)]) -> Option<(Url, String)> {
        let mut seen = HashSet::new();
        let unique = pictures.iter().filter(|(_, p)| seen.insert(p.as_str()));
        let unique: Vec<_> = unique.take(MAX_PICTURES).cloned().collect();
        let compared = stream::iter(unique).map(|(page, picture)| async move {
            let found = self.picture(Url::parse(&picture).ok()?).await?;
            found.is(logo).then_some((page, picture))
        });
        let found = compared
            .buffer_unordered(PICTURES_AT_ONCE)
            .filter_map(ready);
        pin!(found).next().await
    }
}
