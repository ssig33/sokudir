//! `$XDG_CONFIG_HOME/sokudir/config`: `key = value` lines, all optional.

use crate::listing::{Sort, SortKey};
use crate::loc::{SmbLoc, xdg};

#[derive(Clone, Debug)]
pub struct Config {
    pub font: String,
    pub font_size: f32,
    pub light: bool,
    pub hidden: bool,
    pub sort: Sort,
    pub smb: Vec<Server>,
}

/// An `smb = smb://user:password@host` line.
#[derive(Clone, Debug, PartialEq)]
pub struct Server {
    pub loc: SmbLoc,
    pub password: String,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            font: "sans-serif".into(),
            font_size: 14.0,
            light: false,
            hidden: false,
            sort: Sort::new(SortKey::Name),
            smb: vec![],
        }
    }
}

impl Config {
    pub fn load() -> Config {
        let path = xdg("XDG_CONFIG_HOME", ".config").join("config");
        Config::parse(&std::fs::read_to_string(path).unwrap_or_default())
    }

    fn parse(text: &str) -> Config {
        let mut c = Config::default();
        for line in text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')) {
            let Some((key, value)) = line.split_once('=') else {
                eprintln!("sokudir: config: not a `key = value` line: {line}");
                continue;
            };
            let (key, value) = (key.trim(), value.trim());
            let ok = match key {
                "font" => {
                    c.font = value.into();
                    true
                }
                "font_size" => {
                    value.parse().ok().filter(|s| (6.0..=72.0).contains(s)).map(|s| c.font_size = s).is_some()
                }
                "theme" => {
                    c.light = value == "light";
                    matches!(value, "light" | "dark")
                }
                "hidden" => value.parse().map(|h| c.hidden = h).is_ok(),
                "sort" => SortKey::parse(value).map(|k| c.sort = Sort::new(k)).is_some(),
                "smb" => server(value).map(|s| c.smb.push(s)).is_some(),
                _ => false,
            };
            if !ok {
                eprintln!("sokudir: config: ignoring `{line}`");
            }
        }
        c
    }
}

fn server(value: &str) -> Option<Server> {
    let rest = value.strip_prefix("smb://")?.trim_end_matches('/');
    let (login, host) = rest.rsplit_once('@').unwrap_or(("", rest));
    let (user, password) = login.split_once(':').unwrap_or((login, ""));
    if host.is_empty() || host.contains('/') {
        return None;
    }
    let loc = SmbLoc { user: user.into(), host: host.to_lowercase(), ..Default::default() };
    Some(Server { loc, password: password.into() })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_every_key() {
        let c = Config::parse(
            "# comment\nfont = Noto Sans\nfont_size=16\ntheme = light\nhidden = true\nsort = time\nsmb = smb://me:p@ss:w@nas\nbogus = 1\n",
        );
        assert_eq!((c.font.as_str(), c.font_size, c.light, c.hidden), ("Noto Sans", 16.0, true, true));
        assert_eq!(c.sort.key, SortKey::Time);
        assert_eq!((c.smb[0].loc.authority().as_str(), c.smb[0].password.as_str()), ("me@nas", "p@ss:w"));
    }
}
