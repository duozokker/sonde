//! Resolver that only knows addresses the SSRF guard approved.

use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};
use wreq::dns::{Addrs, Name, Resolve, Resolving};

struct Entry {
    addrs: Vec<SocketAddr>,
    users: usize,
}

/// Hostname to approved addresses, for as long as a request needs them. Unknown
/// names fail instead of falling back to system DNS.
#[derive(Clone, Default)]
pub(crate) struct PinnedResolver(Arc<Mutex<HashMap<String, Entry>>>);

/// Keeps one hostname resolvable until dropped.
pub(crate) struct Pin {
    resolver: PinnedResolver,
    host: String,
}

impl PinnedResolver {
    fn entries(&self) -> MutexGuard<'_, HashMap<String, Entry>> {
        // Every critical section leaves the map consistent.
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn pin(&self, host: &str, mut addrs: Vec<SocketAddr>) -> Pin {
        // Port 0 makes the connector use the port of the URL at hand.
        for addr in &mut addrs {
            addr.set_port(0);
        }
        let mut entries = self.entries();
        let entry = entries.entry(host.to_owned()).or_insert(Entry {
            addrs: Vec::new(),
            users: 0,
        });
        entry.addrs = addrs;
        entry.users += 1;
        Pin {
            resolver: self.clone(),
            host: host.to_owned(),
        }
    }
}

impl Drop for Pin {
    fn drop(&mut self) {
        let mut entries = self.resolver.entries();
        if let Some(entry) = entries.get_mut(&self.host) {
            entry.users -= 1;
            if entry.users == 0 {
                entries.remove(&self.host);
            }
        }
    }
}

impl Resolve for PinnedResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let addrs = self.entries().get(name.as_str()).map(|e| e.addrs.clone());
        Box::pin(std::future::ready(match addrs {
            Some(addrs) => Ok(Box::new(addrs.into_iter()) as Addrs),
            None => Err("host was not approved by the egress guard".into()),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn lookup(r: &PinnedResolver, host: &str) -> Option<Vec<SocketAddr>> {
        r.resolve(Name::from(host))
            .await
            .ok()
            .map(Iterator::collect)
    }

    #[tokio::test]
    async fn names_resolve_only_while_pinned() {
        let resolver = PinnedResolver::default();
        let addr: SocketAddr = "93.184.215.14:443".parse().unwrap();
        assert_eq!(lookup(&resolver, "a.test").await, None);

        let first = resolver.pin("a.test", vec![addr]);
        let second = resolver.pin("a.test", vec![addr]);
        drop(first);
        let found = lookup(&resolver, "a.test").await.unwrap();
        assert_eq!(found, ["93.184.215.14:0".parse().unwrap()]);
        assert_eq!(lookup(&resolver, "b.test").await, None);

        drop(second);
        assert_eq!(lookup(&resolver, "a.test").await, None);
        assert!(resolver.entries().is_empty());
    }
}
