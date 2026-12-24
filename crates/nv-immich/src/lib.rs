//! Small, blocking Immich client. Use on a worker thread. Credentials are
//! scoped to one normalised API root, never printed, never sent on redirects.
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::json;
use std::io::{Cursor, Read};
use std::path::Path;
use std::time::Duration;
use ureq::http::{HeaderValue, Response};
use ureq::{Agent, Body, SendBody};

type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    Address,
    Credentials,
    Forbidden,
    Redirect,
    File,
    Network,
    Response,
    Album,
    Http(u16),
}

impl From<ureq::Error> for Error {
    fn from(_: ureq::Error) -> Self {
        Error::Network
    }
}

/// Accept a server, a reverse-proxy base path, or an explicit /api URL.
pub fn api_root(input: &str) -> Result<String> {
    let input = input.trim();
    let url = url::Url::parse(input).map_err(|_| Error::Address)?;
    if !matches!(url.scheme(), "https" | "http")
        || !url.has_host()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || input.contains('\\')
        || input.chars().any(char::is_control)
    {
        return Err(Error::Address);
    }
    let base = url.as_str().trim_end_matches('/');
    Ok(if base.ends_with("/api") { base.to_owned() } else { format!("{base}/api") })
}

/// A password is exchanged for a token immediately and is never part of a client.
pub enum SignIn {
    Password { email: String, password: String },
    ApiKey(String),
    Bearer(String),
}

#[derive(Clone)]
pub struct Client {
    root: String,
    agent: Agent,
    header: HeaderValue,
    api_key: bool,
    version: u32,
    pub user: User,
}

#[derive(Clone, Deserialize)]
pub struct User {
    pub id: String,
    pub email: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Album {
    pub id: String,
    pub album_name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub asset_count: u64,
}

#[derive(Deserialize)]
struct Version {
    major: u32,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Login {
    access_token: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Asset {
    pub id: String,
    pub status: Status,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Created,
    Duplicate,
    Replaced,
}

#[derive(Deserialize)]
struct Membership {
    id: String,
    success: bool,
    error: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct Photo {
    /// Stable frame identifier, for servers up through Immich 2.
    pub frame_id: String,
    pub created: String,
    pub modified: String,
    pub description: String,
    pub date_taken: Option<String>,
    pub coordinates: Option<[f64; 2]>,
    pub favourite: bool,
    pub sidecar: Option<Vec<u8>>,
}

fn checked(response: Response<Body>) -> Result<Response<Body>> {
    match response.status().as_u16() {
        200..=299 => Ok(response),
        300..=399 => Err(Error::Redirect),
        401 => Err(Error::Credentials),
        403 => Err(Error::Forbidden),
        status => Err(Error::Http(status)),
    }
}

fn decode<T: DeserializeOwned>(response: Response<Body>) -> Result<T> {
    checked(response)?.body_mut().with_config().limit(16 * 1024 * 1024).read_json().map_err(|_| Error::Response)
}

fn valid_id(id: &str) -> Result<&str> {
    if id.is_empty() || !id.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_')) {
        return Err(Error::Response);
    }
    Ok(id)
}

impl Client {
    pub fn connect(server: &str, sign_in: SignIn) -> Result<Self> {
        let root = api_root(server)?;
        let agent: Agent = Agent::config_builder()
            .http_status_as_error(false)
            .max_redirects(0)
            .timeout_connect(Some(Duration::from_secs(12)))
            .timeout_global(Some(Duration::from_secs(600)))
            .user_agent(concat!("NegativeVibes/", env!("CARGO_PKG_VERSION")))
            .build()
            .into();
        let version: Version = decode(agent.get(format!("{root}/server/version")).call()?)?;
        let (api_key, token) = match sign_in {
            SignIn::Password { email, password } => {
                if email.trim().is_empty() || password.is_empty() {
                    return Err(Error::Credentials);
                }
                let login: Login = decode(agent.post(format!("{root}/auth/login")).send_json(json!({"email": email.trim(), "password": password}))?)?;
                (false, login.access_token)
            }
            SignIn::ApiKey(key) => (true, key),
            SignIn::Bearer(key) => (false, key),
        };
        let token = token.trim();
        if token.is_empty() || token.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err(Error::Credentials);
        }
        let mut header = HeaderValue::from_str(&if api_key { token.to_owned() } else { format!("Bearer {token}") }).map_err(|_| Error::Credentials)?;
        header.set_sensitive(true);
        let user: User = decode(agent.get(format!("{root}/users/me")).header(if api_key { "x-api-key" } else { "authorization" }, &header).call()?)?;
        valid_id(&user.id)?;
        Ok(Self { root, agent, header, api_key, version: version.major, user })
    }

    pub fn root(&self) -> &str {
        &self.root
    }

    /// Only for the secure system keyring. Never serialize this in preferences.
    pub fn keyring_secret(&self) -> &[u8] {
        self.header.as_bytes()
    }

    pub fn from_keyring(server: &str, value: String) -> Result<Self> {
        let sign_in = match value.strip_prefix("Bearer ") {
            Some(token) => SignIn::Bearer(token.to_owned()),
            None => SignIn::ApiKey(value),
        };
        Self::connect(server, sign_in)
    }

    fn auth(&self) -> &'static str {
        if self.api_key { "x-api-key" } else { "authorization" }
    }

    pub fn albums(&self) -> Result<Vec<Album>> {
        let mut albums: Vec<Album> = decode(self.agent.get(format!("{}/albums", self.root)).header(self.auth(), &self.header).call()?)?;
        albums.sort_by_cached_key(|a| a.album_name.to_lowercase());
        Ok(albums)
    }

    pub fn save_album(&self, id: Option<&str>, name: &str, description: &str) -> Result<Album> {
        if name.trim().is_empty() {
            return Err(Error::Album);
        }
        let request = match id {
            None => self.agent.post(format!("{}/albums", self.root)),
            Some(id) => self.agent.patch(format!("{}/albums/{}", self.root, valid_id(id)?)),
        };
        decode(request.header(self.auth(), &self.header).send_json(json!({"albumName":name.trim(),"description":description.trim()}))?)
    }

    pub fn add_to_album(&self, album: &str, asset: &str) -> Result<()> {
        let rows: Vec<Membership> =
            decode(self.agent.put(format!("{}/albums/{}/assets", self.root, valid_id(album)?)).header(self.auth(), &self.header).send_json(json!({"ids":[valid_id(asset)?]}))?)?;
        if rows.iter().any(|row| row.id == asset && (row.success || row.error.as_deref() == Some("duplicate"))) { Ok(()) } else { Err(Error::Album) }
    }

    /// Sidecars carry the full XMP. Set Immich's library fields separately
    /// so they also work when metadata extraction is disabled on the server.
    pub fn update_metadata(&self, id: &str, photo: &Photo) -> Result<()> {
        let mut data = json!({});
        if !photo.description.trim().is_empty() {
            data["description"] = json!(photo.description);
        }
        if let Some(date) = &photo.date_taken {
            data["dateTimeOriginal"] = json!(date);
        }
        if let Some([latitude, longitude]) = photo.coordinates {
            data["latitude"] = json!(latitude);
            data["longitude"] = json!(longitude);
        }
        if photo.favourite {
            data["isFavorite"] = json!(true);
        }
        if data == json!({}) {
            return Ok(());
        }
        let url = format!("{}/assets/{}", self.root, valid_id(id)?);
        let request = if self.version >= 4 { self.agent.patch(url) } else { self.agent.put(url) };
        checked(request.header(self.auth(), &self.header).send_json(data)?)?;
        Ok(())
    }

    /// A scan may be hundreds of MB. Only the form fields and XMP are held
    /// in memory; the photo is read once, at upload speed.
    pub fn upload(&self, path: &Path, photo: &Photo) -> Result<Asset> {
        let file = std::fs::File::open(path).map_err(|_| Error::File)?;
        let size = file.metadata().map_err(|_| Error::File)?.len();
        let name = path.file_name().ok_or(Error::File)?.to_string_lossy().replace(['"', '\\', '\r', '\n'], "_");
        let mime = match path.extension().and_then(|v| v.to_str()).unwrap_or_default().to_ascii_lowercase().as_str() {
            "jpg" | "jpeg" => "image/jpeg",
            "png" => "image/png",
            "tif" | "tiff" => "image/tiff",
            "dng" => "image/x-adobe-dng",
            _ => return Err(Error::File),
        };
        let mut random = [0u8; 16];
        getrandom::fill(&mut random).map_err(|_| Error::File)?;
        let boundary = format!("nv-{:032x}", u128::from_ne_bytes(random));
        let mut head = Vec::new();
        let mut field = |key: &str, value: &str| {
            head.extend(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{key}\"\r\n\r\n{value}\r\n").as_bytes());
        };
        if self.version < 3 {
            field("deviceId", "negative-vibes");
            field("deviceAssetId", valid_id(&photo.frame_id)?);
        }
        field("fileCreatedAt", &photo.created);
        field("fileModifiedAt", &photo.modified);
        if photo.favourite {
            field("isFavorite", "true");
        }
        head.extend(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"assetData\"; filename=\"{name}\"\r\nContent-Type: {mime}\r\n\r\n").as_bytes());
        let mut tail = Vec::new();
        if let Some(sidecar) = &photo.sidecar {
            tail.extend(
                format!("\r\n--{boundary}\r\nContent-Disposition: form-data; name=\"sidecarData\"; filename=\"{name}.xmp\"\r\nContent-Type: application/xml\r\n\r\n").as_bytes(),
            );
            tail.extend(sidecar);
        }
        tail.extend(format!("\r\n--{boundary}--\r\n").as_bytes());
        let length = size + (head.len() + tail.len()) as u64;
        let mut stream = Cursor::new(head).chain(file.take(size)).chain(Cursor::new(tail));
        let asset: Asset = decode(
            self.agent
                .post(format!("{}/assets", self.root))
                .header(self.auth(), &self.header)
                .header("Content-Type", format!("multipart/form-data; boundary={boundary}"))
                .header("Content-Length", length.to_string())
                .send(SendBody::from_reader(&mut stream))?,
        )?;
        valid_id(&asset.id)?;
        Ok(asset)
    }
}

#[cfg(test)]
mod tests;
