//! Immich session storage and retryable upload steps. No credentials in
//! roll.json, preferences, the queue or log messages.
use crate::i18n::tr;
use nv_immich::{Asset, Client, Error, Photo, SignIn, Status, api_root};
use std::path::Path;

fn attributes(server: &str) -> [(&str, &str); 3] {
    [("application", crate::config::APP_ID), ("service", "immich"), ("server", server)]
}

pub fn sign_in(server: &str, credentials: Option<SignIn>, remember: bool) -> Result<(Client, bool), Error> {
    let root = api_root(server)?;
    let Some(credentials) = credentials else {
        let saved = futures_lite::future::block_on(async {
            let keyring = oo7::Keyring::new().await.ok()?;
            let items = keyring.search_items(&attributes(&root)).await.ok()?;
            String::from_utf8(items.first()?.secret().await.ok()?.to_vec()).ok()
        })
        .ok_or(Error::Credentials)?;
        return Client::from_keyring(&root, saved).map(|c| (c, true));
    };
    let client = Client::connect(&root, credentials)?;
    let saved = remember
        && futures_lite::future::block_on(async {
            let Ok(keyring) = oo7::Keyring::new().await else { return false };
            keyring.create_item("Negative Vibes · Immich", &attributes(&root), client.keyring_secret(), true).await.is_ok()
        });
    Ok((client, saved))
}

pub fn forget(root: &str) -> bool {
    futures_lite::future::block_on(async {
        let Ok(keyring) = oo7::Keyring::new().await else { return false };
        keyring.delete(&attributes(root)).await.is_ok()
    })
}

pub fn message(error: Error) -> String {
    match error {
        Error::Address => tr("Check the Immich server URL. Use https:// or http:// without credentials or a query.").into(),
        Error::Credentials => tr("Sign in again or check your Immich credentials.").into(),
        Error::Forbidden => tr("Immich denied access. Check the key permissions for the user, assets and albums.").into(),
        Error::Redirect => tr("Use the final Immich server address. Redirects are disabled.").into(),
        Error::File => tr("The exported file could not be read.").into(),
        Error::Network => tr("Could not reach Immich. Check the server address, network and certificate.").into(),
        Error::Response => tr("Unexpected Immich response. Check the server address and version.").into(),
        Error::Album => tr("Immich could not add this photo to the album.").into(),
        Error::Http(status) => tr_format!("Immich returned HTTP {status}", status = status),
    }
}

#[derive(Clone, Debug)]
pub struct Destination {
    pub server: String,
    pub user: String,
    pub album: Option<String>,
    pub metadata: bool,
    pub update_duplicates: bool,
}

impl Destination {
    pub fn matches(&self, client: &Client) -> bool {
        self.server == client.root() && self.user == client.user.id
    }
}

#[derive(Clone, Debug)]
pub enum State {
    Waiting,
    Sending,
    Done { duplicate: bool },
    Failed(Error),
}

#[derive(Debug, Clone)]
pub struct Transfer {
    pub destination: Destination,
    pub photo: Photo,
    pub state: State,
    pub asset: Option<Asset>,
    pub album_done: bool,
}

impl Transfer {
    pub fn active(&self) -> bool {
        matches!(self.state, State::Waiting | State::Sending)
    }

    /// Retain the asset id after a partial failure. A retry of album or
    /// metadata writes must not upload the file again.
    pub fn run(mut self, client: &Client, path: &Path) -> Self {
        self.state = match self.send(client, path) {
            Ok(duplicate) => State::Done { duplicate },
            Err(e) => State::Failed(e),
        };
        self
    }

    fn send(&mut self, client: &Client, path: &Path) -> Result<bool, Error> {
        if !self.destination.matches(client) {
            return Err(Error::Credentials);
        }
        if self.asset.is_none() {
            self.asset = Some(client.upload(path, &self.photo)?);
        }
        let asset = self.asset.as_ref().ok_or(Error::Response)?;
        if let Some(album) = &self.destination.album
            && !self.album_done
        {
            client.add_to_album(album, &asset.id)?;
            self.album_done = true;
        }
        let duplicate = asset.status == Status::Duplicate;
        if self.destination.metadata && (!duplicate || self.destination.update_duplicates) {
            client.update_metadata(&asset.id, &self.photo)?;
        }
        Ok(duplicate)
    }
}

/// Partial dates remain in XMP, without inventing a day in Immich.
pub fn taken_at(input: &str) -> Option<String> {
    let input = input.trim();
    if !nv_export::metadata::valid_date(input) || input.len() < 10 {
        return None;
    }
    let timestamp = match input.len() {
        10 => format!("{input}T12:00:00"),
        16 => format!("{input}:00"),
        _ => input.to_owned(),
    };
    glib::DateTime::from_iso8601(&timestamp, Some(&glib::TimeZone::local())).ok()?.format_iso8601().ok().map(|s| s.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn dates_keep_their_precision() {
        assert!(taken_at("1999").is_none());
        assert!(taken_at("2002-09").is_none());
        assert!(taken_at("2002-02-31").is_none());
        assert!(taken_at("2002-09-11").unwrap().starts_with("2002-09-11T12:00:00"));
        assert!(taken_at("2002-09-11T08:13").unwrap().starts_with("2002-09-11T08:13:00"));
    }
}
