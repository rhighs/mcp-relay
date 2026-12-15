use std::collections::BTreeSet;
use std::future::Future;

use anyhow::{Result, bail};
use rmcp::model::{PaginatedRequestParams, Prompt, Resource, ResourceTemplate, Tool};
use rmcp::service::{Peer, RoleClient};

const MAX_ITEMS: usize = 10_000;

const MAX_PAGES: usize = 100;

struct Page<T> {
    items: Vec<T>,
    cursor: Option<String>,
}

async fn collect<T, F, Fut>(mut fetch: F) -> Result<Vec<T>>
where
    F: FnMut(Option<PaginatedRequestParams>) -> Fut,
    Fut: Future<Output = Result<Page<T>>>,
{
    let mut items = Vec::new();
    let mut cursor = None;
    let mut seen = BTreeSet::new();

    for _ in 0..MAX_PAGES {
        let request = cursor
            .take()
            .map(|cursor| PaginatedRequestParams::default().with_cursor(Some(cursor)));
        let page = fetch(request).await?;

        if items.len() + page.items.len() > MAX_ITEMS {
            bail!("upstream catalogue exceeds {MAX_ITEMS} items");
        }
        items.extend(page.items);

        let Some(next) = page.cursor.filter(|cursor| !cursor.is_empty()) else {
            return Ok(items);
        };
        if !seen.insert(next.clone()) {
            bail!("upstream repeated a pagination cursor");
        }
        cursor = Some(next);
    }

    bail!("upstream catalogue exceeds {MAX_PAGES} pages")
}

pub(crate) async fn tools(peer: &Peer<RoleClient>) -> Result<Vec<Tool>> {
    if peer
        .peer_info()
        .is_none_or(|info| info.capabilities.tools.is_none())
    {
        return Ok(Vec::new());
    }

    collect(|request| async move {
        let result = peer.list_tools(request).await?;
        Ok(Page {
            items: result.tools,
            cursor: result.next_cursor,
        })
    })
    .await
}

pub(crate) async fn prompts(peer: &Peer<RoleClient>) -> Result<Vec<Prompt>> {
    if peer
        .peer_info()
        .is_none_or(|info| info.capabilities.prompts.is_none())
    {
        return Ok(Vec::new());
    }

    collect(|request| async move {
        let result = peer.list_prompts(request).await?;
        Ok(Page {
            items: result.prompts,
            cursor: result.next_cursor,
        })
    })
    .await
}

pub(crate) async fn resources(peer: &Peer<RoleClient>) -> Result<Vec<Resource>> {
    if peer
        .peer_info()
        .is_none_or(|info| info.capabilities.resources.is_none())
    {
        return Ok(Vec::new());
    }

    collect(|request| async move {
        let result = peer.list_resources(request).await?;
        Ok(Page {
            items: result.resources,
            cursor: result.next_cursor,
        })
    })
    .await
}

pub(crate) async fn templates(peer: &Peer<RoleClient>) -> Result<Vec<ResourceTemplate>> {
    if peer
        .peer_info()
        .is_none_or(|info| info.capabilities.resources.is_none())
    {
        return Ok(Vec::new());
    }

    collect(|request| async move {
        let result = peer.list_resource_templates(request).await?;
        Ok(Page {
            items: result.resource_templates,
            cursor: result.next_cursor,
        })
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn rejects_cycles_and_excessive_catalogues() {
        let cycle = collect(|_| async {
            Ok(Page {
                items: vec![1],
                cursor: Some("same".into()),
            })
        })
        .await;
        assert!(cycle.is_err(), "pagination cycles must terminate");

        let excessive = collect(|_| async {
            Ok(Page {
                items: vec![0; MAX_ITEMS + 1],
                cursor: None,
            })
        })
        .await;
        assert!(
            excessive.is_err(),
            "catalogues must have a finite memory bound"
        );

        let empty = collect(|_| async {
            Ok(Page::<u8> {
                items: Vec::new(),
                cursor: None,
            })
        })
        .await
        .unwrap();
        assert!(empty.is_empty());

        let blank_cursor = collect(|_| async {
            Ok(Page {
                items: vec![1_u8],
                cursor: Some(String::new()),
            })
        })
        .await
        .unwrap();
        assert_eq!(blank_cursor, [1]);
    }
}
