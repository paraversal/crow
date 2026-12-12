//! Connect to Server's model: reading what's typed as a server address, favourite
//! servers (`servers.toml`, edited by people and by Crow) and recent ones (state).
//! A password is never kept: any `user:password@` part is dropped on reading.

use std::net::Ipv6Addr;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use toml_edit::{ArrayOfTables, Item, Table, value};

use crate::{config, edit_toml};

/// The documented default `servers.toml`, written on first launch.
pub const DEFAULT_SERVERS: &str = r#"# Favorite servers, listed in Go ▸ Connect to Server…. The sheet's + and −
# buttons edit this file and keep your comments.
#
# Each entry is a [[server]] table with one key:
#
#   address   smb://, afp://, nfs://, http:// or https:// (WebDAV). Without a
#             scheme it means smb://. A user name or password written here is
#             ignored: macOS asks for them and can keep them in your Keychain.
#
# Example:
#
# [[server]]
# address = "smb://nas.local/media"
"#;

/// The schemes macOS mounts that Crow offers.
const SCHEMES: [&str; 5] = ["smb", "afp", "nfs", "http", "https"];

/// How many recent servers are kept.
pub const RECENT_SERVERS: usize = 10;

/// A server address as Crow shows and stores it: `scheme://host[:port][/path]`,
/// the path readable (not percent-encoded), with no user name or password.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServerAddress {
    scheme: String,
    /// An IPv6 host keeps its brackets.
    host: String,
    port: Option<u16>,
    /// Empty, or starting with `/` and not ending with one.
    path: String,
}

impl ServerAddress {
    /// Read a typed address. A bare host (with or without a port or a path) means `smb://`.
    pub fn parse(text: &str) -> Result<Self, String> {
        let text = text.trim();
        if text.is_empty() {
            return Err("Type a server address".into());
        }
        if text.chars().any(char::is_control) {
            return Err("A server address can't contain control characters".into());
        }
        let (scheme, rest) = match text.split_once("://") {
            Some((scheme, rest)) => (scheme.to_ascii_lowercase(), rest),
            None => ("smb".to_owned(), text),
        };
        if !SCHEMES.contains(&scheme.as_str()) {
            return Err(format!("Crow can't connect to {scheme}:// — use smb, afp, nfs, http or https"));
        }
        let (authority, path) = match rest.find('/') {
            Some(at) => rest.split_at(at),
            None => (rest, ""),
        };
        // Everything up to the last @ is a user name, maybe with a password: dropped.
        let authority = authority.rsplit_once('@').map_or(authority, |(_, host)| host);
        let (host, port) = split_port(authority)?;
        let path = percent_decode(path);
        if path.chars().any(char::is_control) {
            return Err("A server address can't contain control characters".into());
        }
        Ok(Self { scheme, host, port, path: path.trim_end_matches('/').to_owned() })
    }

    /// The URL to mount, percent-encoded.
    pub fn url(&self) -> String {
        format!("{}://{}{}", self.scheme, self.authority(), percent_encode(&self.path))
    }

    /// The host, port and path without the scheme: what the bottom bar names.
    pub fn short(&self) -> String {
        format!("{}{}", self.authority(), self.path)
    }

    fn authority(&self) -> String {
        match self.port {
            Some(port) => format!("{}:{port}", self.host),
            None => self.host.clone(),
        }
    }

    /// Whether both name the same place: schemes and hosts don't mind case.
    pub fn same(&self, other: &Self) -> bool {
        self.scheme == other.scheme
            && self.host.eq_ignore_ascii_case(&other.host)
            && self.port == other.port
            && self.path == other.path
    }
}

impl std::fmt::Display for ServerAddress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}://{}{}", self.scheme, self.authority(), self.path)
    }
}

/// `host`, `host:port`, `[v6]`, `[v6]:port` or a bare IPv6 address.
fn split_port(authority: &str) -> Result<(String, Option<u16>), String> {
    let invalid = || format!("“{authority}” is not a server name");
    let number = |port: &str| match port.parse::<u16>() {
        Ok(port) if port > 0 => Ok(port),
        _ => Err(format!("“{port}” is not a port number")),
    };
    let v6 = |host: &str| host.split('%').next().unwrap_or(host).parse::<Ipv6Addr>().is_ok();
    if let Some(rest) = authority.strip_prefix('[') {
        let (host, after) = rest.split_once(']').ok_or_else(invalid)?;
        if !v6(host) {
            return Err(invalid());
        }
        let port = match after {
            "" => None,
            _ => Some(number(after.strip_prefix(':').ok_or_else(invalid)?)?),
        };
        return Ok((format!("[{host}]"), port));
    }
    if authority.matches(':').count() > 1 {
        return if v6(authority) { Ok((format!("[{authority}]"), None)) } else { Err(invalid()) };
    }
    let (host, port) = match authority.split_once(':') {
        Some((host, port)) => (host, Some(number(port)?)),
        None => (authority, None),
    };
    if host.is_empty() || !host.chars().all(|c| c.is_alphanumeric() || matches!(c, '-' | '.' | '_')) {
        return Err(invalid());
    }
    Ok((host.to_owned(), port))
}

fn percent_decode(path: &str) -> String {
    let bytes = path.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = |at: usize| bytes.get(at).and_then(|b| (*b as char).to_digit(16));
        match (bytes[i], hex(i + 1), hex(i + 2)) {
            (b'%', Some(high), Some(low)) => {
                out.push((high * 16 + low) as u8);
                i += 3;
            }
            (byte, ..) => {
                out.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8(out).unwrap_or_else(|_| path.to_owned())
}

fn percent_encode(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for byte in path.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~!$&'()*+,;=:@/".contains(&byte) {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// The favourite servers, in file order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Servers {
    pub favorites: Vec<ServerAddress>,
}

impl Servers {
    pub fn parse(text: &str) -> Result<Self, String> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct File {
            #[serde(default)]
            server: Vec<toml::Spanned<Entry>>,
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Entry {
            address: String,
        }
        let file: File = toml::from_str(text).map_err(|e| config::parse_error(&e, text))?;
        let mut favorites: Vec<ServerAddress> = Vec::new();
        for entry in file.server {
            let line = text[..entry.span().start].matches('\n').count() + 1;
            let address = ServerAddress::parse(&entry.get_ref().address).map_err(|e| format!("line {line}: {e}"))?;
            if !favorites.iter().any(|known| known.same(&address)) {
                favorites.push(address);
            }
        }
        Ok(Self { favorites })
    }

    pub fn is_favorite(&self, address: &ServerAddress) -> bool {
        self.favorites.iter().any(|known| known.same(address))
    }
}

pub fn servers_path(config_dir: &Path) -> PathBuf {
    config_dir.join("servers.toml")
}

/// Load `servers.toml`, writing the documented default first if it's missing.
pub fn load_servers(config_dir: &Path) -> Result<Servers, String> {
    let path = servers_path(config_dir);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            config::write_atomic(&path, DEFAULT_SERVERS).map_err(|e| format!("{}: {e}", path.display()))?;
            DEFAULT_SERVERS.to_owned()
        }
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    Servers::parse(&text).map_err(|e| config::file_message(&path, e))
}

/// Add `address` to the favourites, or take it out, keeping the file's comments.
pub fn set_favorite_server(config_dir: &Path, address: &ServerAddress, favorite: bool) -> Result<(), String> {
    let path = servers_path(config_dir);
    edit_toml(&path, DEFAULT_SERVERS, |doc| {
        let listed = |table: &Table| {
            table
                .get("address")
                .and_then(Item::as_str)
                .and_then(|text| ServerAddress::parse(text).ok())
                .is_some_and(|known| known.same(address))
        };
        if !doc.contains_key("server") {
            if !favorite {
                return Ok(());
            }
            // The first table goes after the file's comments, not above them.
            let trailing = doc.trailing().as_str().unwrap_or_default().to_owned();
            let mut table = Table::new();
            table["address"] = value(address.to_string());
            if !trailing.is_empty() {
                table.decor_mut().set_prefix(format!("{trailing}\n"));
                doc.set_trailing("");
            }
            let mut array = ArrayOfTables::new();
            array.push(table);
            doc["server"] = Item::ArrayOfTables(array);
            return Ok(());
        }
        let array = doc["server"]
            .as_array_of_tables_mut()
            .ok_or_else(|| "servers.toml: `server` must be an array of tables".to_owned())?;
        if favorite {
            if !array.iter().any(listed) {
                let mut table = Table::new();
                table["address"] = value(address.to_string());
                array.push(table);
            }
        } else {
            // A removed entry's comments (the file's header, above the first one) stay.
            let mut kept = String::new();
            let mut index = 0;
            while index < array.len() {
                let table = array.get(index).expect("index is in range");
                if listed(table) {
                    let prefix = table.decor().prefix().and_then(|p| p.as_str()).unwrap_or_default();
                    if prefix.contains('#') {
                        kept.push_str(prefix);
                    }
                    array.remove(index);
                } else {
                    index += 1;
                }
            }
            if !kept.is_empty() {
                if let Some(next) = array.get_mut(0) {
                    let prefix = next.decor().prefix().and_then(|p| p.as_str()).unwrap_or_default().to_owned();
                    next.decor_mut().set_prefix(format!("{kept}{prefix}"));
                } else {
                    let trailing = doc.trailing().as_str().unwrap_or_default().to_owned();
                    doc.remove("server");
                    doc.set_trailing(format!("{kept}{trailing}"));
                }
            }
        }
        Ok(())
    })
}

/// Servers connected to, newest first, in the state folder.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RecentServers {
    addresses: Vec<String>,
}

impl RecentServers {
    /// The remembered servers, newest first; lines that no longer read as one are skipped.
    pub fn addresses(&self) -> Vec<ServerAddress> {
        self.addresses.iter().filter_map(|text| ServerAddress::parse(text).ok()).collect()
    }

    /// Put `address` first, dropping an older mention, and keep [`RECENT_SERVERS`].
    pub fn push(&mut self, address: &ServerAddress) {
        self.addresses.retain(|text| !ServerAddress::parse(text).is_ok_and(|known| known.same(address)));
        self.addresses.insert(0, address.to_string());
        self.addresses.truncate(RECENT_SERVERS);
    }

    /// A missing or broken file means nothing remembered: state, not config.
    pub fn load(path: &Path) -> Self {
        std::fs::read_to_string(path).ok().and_then(|text| serde_json::from_str(&text).ok()).unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        let text = serde_json::to_string(self).map_err(std::io::Error::other)?;
        config::write_atomic(path, &text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(text: &str) -> String {
        ServerAddress::parse(text).unwrap().to_string()
    }

    #[test]
    fn a_bare_host_means_smb_and_ports_and_paths_stay() {
        assert_eq!(read("nas.local"), "smb://nas.local");
        assert_eq!(read("  nas/media/ "), "smb://nas/media");
        assert_eq!(read("10.0.0.2:1445/share"), "smb://10.0.0.2:1445/share");
        assert_eq!(read("AFP://Old-Mac/Data"), "afp://Old-Mac/Data");
        assert_eq!(read("nfs://server/export/home"), "nfs://server/export/home");
        assert_eq!(read("https://cloud.example.com:8443/dav/"), "https://cloud.example.com:8443/dav");
        assert_eq!(read("http://127.0.0.1:8080"), "http://127.0.0.1:8080");
    }

    #[test]
    fn ipv6_hosts_are_bracketed() {
        assert_eq!(read("fe80::1"), "smb://[fe80::1]");
        assert_eq!(read("[::1]:445/share"), "smb://[::1]:445/share");
        assert_eq!(read("smb://[fe80::1%en0]/x"), "smb://[fe80::1%en0]/x");
    }

    #[test]
    fn user_names_and_passwords_are_dropped() {
        assert_eq!(read("sam@nas/media"), "smb://nas/media");
        assert_eq!(read("smb://sam:s3cret@nas"), "smb://nas");
        assert_eq!(read("smb://DOMAIN;sam:p@ss@nas/x"), "smb://nas/x");
        // An @ in a path is part of the name.
        assert_eq!(read("smb://nas/a@b"), "smb://nas/a@b");
    }

    #[test]
    fn paths_are_readable_in_the_list_and_encoded_in_the_url() {
        let address = ServerAddress::parse("smb://nas/Media Files/Jos\u{e9}’s #1").unwrap();
        assert_eq!(address.to_string(), "smb://nas/Media Files/Jos\u{e9}’s #1");
        assert_eq!(address.url(), "smb://nas/Media%20Files/Jos%C3%A9%E2%80%99s%20%231");
        assert_eq!(ServerAddress::parse(&address.url()).unwrap(), address, "pasting the URL reads the same");
        assert_eq!(read("smb://nas/100%"), "smb://nas/100%");
        assert_eq!(address.short(), "nas/Media Files/Jos\u{e9}’s #1");
    }

    #[test]
    fn what_is_not_a_server_address_is_refused() {
        for bad in [
            "",
            "   ",
            "ftp://host",
            "file:///etc",
            "smb://",
            "smb:///share",
            "my nas",
            "nas:0",
            "nas:99999",
            "nas:x",
            "[::1",
            "[nas]",
            "a:b:c",
            "nas\nother",
            "smb://nas/%0Ax",
        ] {
            assert!(ServerAddress::parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn recent_servers_are_newest_first_without_repeats_and_capped() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("state/recent-servers.json");
        let mut recent = RecentServers::load(&file);
        for n in 0..RECENT_SERVERS + 2 {
            recent.push(&ServerAddress::parse(&format!("host{n}")).unwrap());
        }
        recent.push(&ServerAddress::parse("HOST5").unwrap());
        let names: Vec<String> = recent.addresses().iter().map(ServerAddress::short).collect();
        assert_eq!(names.len(), RECENT_SERVERS);
        assert_eq!(&names[..3], ["HOST5", "host11", "host10"]);
        assert_eq!(names.iter().filter(|name| name.eq_ignore_ascii_case("host5")).count(), 1);
        recent.save(&file).unwrap();
        assert_eq!(RecentServers::load(&file), recent);
        std::fs::write(&file, "{ not json").unwrap();
        assert_eq!(RecentServers::load(&file), RecentServers::default());
    }

    #[test]
    fn favorites_are_written_and_removed_keeping_comments() {
        let dir = tempfile::tempdir().unwrap();
        let path = servers_path(dir.path());
        assert_eq!(load_servers(dir.path()).unwrap(), Servers::default());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), DEFAULT_SERVERS);
        let nas = ServerAddress::parse("nas/media").unwrap();
        let web = ServerAddress::parse("https://cloud.example.com/dav").unwrap();

        set_favorite_server(dir.path(), &nas, true).unwrap();
        set_favorite_server(dir.path(), &nas, true).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with(DEFAULT_SERVERS), "the header stays on top: {text}");
        assert_eq!(text.matches("address = \"smb://nas/media\"").count(), 1, "{text}");

        std::fs::write(
            &path,
            text + "\n# the cloud one\n[[server]]\naddress = \"https://cloud.example.com/dav\" # web\n",
        )
        .unwrap();
        assert_eq!(load_servers(dir.path()).unwrap().favorites, vec![nas.clone(), web.clone()]);

        set_favorite_server(dir.path(), &nas, false).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with(DEFAULT_SERVERS), "{text}");
        assert!(text.contains("# the cloud one") && text.contains("# web"), "{text}");
        assert_eq!(load_servers(dir.path()).unwrap().favorites, vec![web.clone()]);

        set_favorite_server(dir.path(), &web, false).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("# Favorite servers"), "{text}");
        assert_eq!(load_servers(dir.path()).unwrap(), Servers::default());
        set_favorite_server(dir.path(), &web, true).unwrap();
        assert_eq!(load_servers(dir.path()).unwrap().favorites, vec![web]);
    }

    #[test]
    fn a_broken_file_names_the_line() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(servers_path(dir.path()), "\n[[server]]\naddress = \"ftp://x\"\n").unwrap();
        let error = load_servers(dir.path()).unwrap_err();
        assert!(error.contains("servers.toml line 2:"), "{error}");
        std::fs::write(servers_path(dir.path()), "[[server]]\naddres = \"nas\"\n").unwrap();
        assert!(load_servers(dir.path()).is_err());
    }
}
