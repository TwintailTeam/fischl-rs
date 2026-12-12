use crate::utils::error::{FischlError, Result};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use tokio::io::AsyncWriteExt;

macro_rules! io {
    ($parser:expr, $call:ident($path:expr $(, $arg:expr)*)) => {
        (if $parser.async_mode { tokio::fs::$call($path $(, $arg)*).await } else { std::fs::$call($path $(, $arg)*) }).map_err(|error| FischlError::Io { path: AsRef::<Path>::as_ref($path).to_path_buf(), error })
    };
}

#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    String(String),
    Int32(i32),
    Float32(f32),
    Pointer(i32),
    WideString(String),
    Color(i32),
    UInt64(u64),
    Int64(i64),
    Map(Vdf),
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Vdf(pub Vec<(String, Value)>);

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Shortcut {
    pub app_id: u32,
    pub app_name: String,
    pub exe: String,
    pub start_dir: String,
    pub icon: String,
    pub shortcut_path: String,
    pub launch_options: String,
    pub is_hidden: bool,
    pub allow_desktop_config: bool,
    pub allow_overlay: bool,
    pub open_vr: bool,
    pub devkit: bool,
    pub devkit_game_id: String,
    pub devkit_override_app_id: u32,
    pub last_play_time: u32,
    pub flatpak_app_id: String,
    pub sort_as: String,
    pub tags: Vec<String>,
    source: Vdf,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct CompatTool {
    pub name: String,
    pub install_path: String,
    pub display_name: String,
    pub from_oslist: String,
    pub to_oslist: String,
    source: Vdf,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ToolManifest {
    pub version: u32,
    pub commandline: String,
    pub commandline_waitforexitandrun: String,
    pub commandline_getnativepath: String,
    pub commandline_getcompatpath: String,
    pub require_tool_appid: u32,
    pub use_sessions: bool,
    pub use_tool_subprocess_reaper: bool,
    pub compatmanager_layer_name: String,
    pub filter_exclusive_priority: u32,
    pub unlisted: bool,
    source: Vdf,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct AppBuild {
    pub app_id: u32,
    pub desc: String,
    pub content_root: String,
    pub build_output: String,
    pub set_live: String,
    pub local: String,
    pub preview: bool,
    pub verbose: bool,
    pub no_baseline: bool,
    pub depots: Vec<AppBuildDepot>,
    source: Vdf,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct AppBuildDepot {
    pub depot_id: u32,
    pub file: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct DepotBuild {
    pub depot_id: u32,
    pub content_root: String,
    pub install_script: String,
    pub file_mappings: Vec<FileMapping>,
    pub file_exclusions: Vec<String>,
    pub file_properties: Vec<FileProperties>,
    source: Vdf,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct FileMapping {
    pub local_path: String,
    pub depot_path: String,
    pub recursive: bool,
    source: Vdf,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct FileProperties {
    pub local_path: String,
    pub attributes: String,
    source: Vdf,
}

#[derive(Debug, Clone)]
pub struct VdfParser {
    path: PathBuf,
    binary_mode: bool,
    async_mode: bool,
}

pub fn shortcut_id(exe: &str, app_name: &str) -> u32 { ttarchive::utils::crc32::checksum(format!("{exe}{app_name}").as_bytes()) | 0x8000_0000 }

pub fn shortcut_game_id(app_id: u32) -> u64 { (u64::from(app_id) << 32) | 0x0200_0000 }

impl Vdf {
    pub fn get(&self, path: &str) -> Option<&Value> {
        let (map, key) = match path.rsplit_once('/') {
            Some((parent, key)) => match self.get(parent)? {
                Value::Map(map) => (map, key),
                _ => return None,
            },
            None => (self, path),
        };
        map.0.iter().find(|(name, _)| name.eq_ignore_ascii_case(key)).map(|(_, value)| value)
    }

    pub fn set(&mut self, path: &str, value: Value) {
        let (key, value) = match path.split_once('/') {
            Some((key, rest)) => {
                let mut map = if let Some(Value::Map(map)) = self.get(key) { map.clone() } else { Vdf::default() };
                map.set(rest, value);
                (key, Value::Map(map))
            }
            None => (path, value),
        };
        match self.0.iter_mut().find(|(name, _)| name.eq_ignore_ascii_case(key)) {
            Some((_, slot)) => *slot = value,
            None => self.0.push((key.to_owned(), value)),
        }
    }

    pub fn shortcuts(&self) -> Vec<Shortcut> {
        let Some(Value::Map(list)) = self.get("shortcuts") else { return Vec::new() };
        let maps = list.0.iter().filter_map(|(_, value)| if let Value::Map(map) = value { Some(map) } else { None });
        maps.map(|map| {
            let text = |key| if let Some(Value::String(text)) = map.get(key) { text.clone() } else { String::new() };
            let number = |key| if let Some(Value::Int32(number)) = map.get(key) { *number as u32 } else { 0 };
            let [app_name, exe, start_dir, icon, shortcut_path, launch_options, devkit_game_id, flatpak_app_id, sort_as] = ["AppName", "Exe", "StartDir", "icon", "ShortcutPath", "LaunchOptions", "DevkitGameID", "FlatpakAppID", "sortas"].map(text);
            let [app_id, devkit_override_app_id, last_play_time] = ["appid", "DevkitOverrideAppID", "LastPlayTime"].map(number);
            let [is_hidden, allow_desktop_config, allow_overlay, open_vr, devkit] = ["IsHidden", "AllowDesktopConfig", "AllowOverlay", "OpenVR", "Devkit"].map(|key| number(key) != 0);
            let tags = if let Some(Value::Map(tags)) = map.get("tags") { tags.0.iter().filter_map(|(_, tag)| if let Value::String(tag) = tag { Some(tag.clone()) } else { None }).collect() } else { Vec::new() };
            Shortcut { app_id, app_name, exe, start_dir, icon, shortcut_path, launch_options, is_hidden, allow_desktop_config, allow_overlay, open_vr, devkit, devkit_game_id, devkit_override_app_id, last_play_time, flatpak_app_id, sort_as, tags, source: map.clone() }
        })
        .collect()
    }

    pub fn set_shortcuts(&mut self, shortcuts: &[Shortcut]) {
        let text = |key, value: &String| (key, Value::String(value.clone()), value.is_empty());
        let number = |key, value: u32| (key, Value::Int32(value as i32), value == 0);
        let flag = |key, value: bool| (key, Value::Int32(i32::from(value)), !value);
        let list = shortcuts.iter().enumerate().map(|(index, s)| {
            let fields = [
                number("appid", s.app_id),
                text("AppName", &s.app_name),
                text("Exe", &s.exe),
                text("StartDir", &s.start_dir),
                text("icon", &s.icon),
                text("ShortcutPath", &s.shortcut_path),
                text("LaunchOptions", &s.launch_options),
                flag("IsHidden", s.is_hidden),
                flag("AllowDesktopConfig", s.allow_desktop_config),
                flag("AllowOverlay", s.allow_overlay),
                flag("OpenVR", s.open_vr),
                flag("Devkit", s.devkit),
                text("DevkitGameID", &s.devkit_game_id),
                number("DevkitOverrideAppID", s.devkit_override_app_id),
                number("LastPlayTime", s.last_play_time),
                text("FlatpakAppID", &s.flatpak_app_id),
                text("sortas", &s.sort_as),
                ("tags", Value::Map(Vdf(s.tags.iter().enumerate().map(|(index, tag)| (index.to_string(), Value::String(tag.clone()))).collect())), s.tags.is_empty()),
            ];
            let mut map = s.source.clone();
            for (key, value, default) in fields {
                if !default || s.source.0.is_empty() || map.get(key).is_some() {
                    map.set(key, value);
                }
            }
            (index.to_string(), Value::Map(map))
        });
        self.set("shortcuts", Value::Map(Vdf(list.collect())));
    }

    pub fn compat_tools(&self) -> Vec<CompatTool> {
        let Some(Value::Map(list)) = self.get("compatibilitytools/compat_tools") else { return Vec::new() };
        let text = |map: &Vdf, key| if let Some(Value::String(text)) = map.get(key) { text.clone() } else { String::new() };
        list.0
            .iter()
            .filter_map(|(name, value)| if let Value::Map(map) = value { Some((name, map)) } else { None })
            .map(|(name, map)| CompatTool { name: name.clone(), install_path: text(map, "install_path"), display_name: text(map, "display_name"), from_oslist: text(map, "from_oslist"), to_oslist: text(map, "to_oslist"), source: map.clone() })
            .collect()
    }

    pub fn set_compat_tools(&mut self, tools: &[CompatTool]) {
        let list = tools.iter().map(|tool| {
            let mut map = tool.source.clone();
            for (key, value) in [("install_path", &tool.install_path), ("display_name", &tool.display_name), ("from_oslist", &tool.from_oslist), ("to_oslist", &tool.to_oslist)] {
                if !value.is_empty() || map.get(key).is_some() {
                    map.set(key, Value::String(value.clone()));
                }
            }
            (tool.name.clone(), Value::Map(map))
        });
        self.set("compatibilitytools/compat_tools", Value::Map(Vdf(list.collect())));
    }

    pub fn tool_manifest(&self) -> Option<ToolManifest> {
        let Some(Value::Map(map)) = self.get("manifest") else { return None };
        let text = |key| if let Some(Value::String(text)) = map.get(key) { text.clone() } else { String::new() };
        let [commandline, commandline_waitforexitandrun, commandline_getnativepath, commandline_getcompatpath, compatmanager_layer_name] = ["commandline", "commandline_waitforexitandrun", "commandline_getnativepath", "commandline_getcompatpath", "compatmanager_layer_name"].map(text);
        let [version, require_tool_appid, filter_exclusive_priority, use_sessions, use_tool_subprocess_reaper, unlisted] = ["version", "require_tool_appid", "filter_exclusive_priority", "use_sessions", "use_tool_subprocess_reaper", "unlisted"].map(|key| text(key).trim().parse::<u32>().unwrap_or(0));
        let [use_sessions, use_tool_subprocess_reaper, unlisted] = [use_sessions, use_tool_subprocess_reaper, unlisted].map(|flag| flag != 0);
        Some(ToolManifest { version, commandline, commandline_waitforexitandrun, commandline_getnativepath, commandline_getcompatpath, require_tool_appid, use_sessions, use_tool_subprocess_reaper, compatmanager_layer_name, filter_exclusive_priority, unlisted, source: map.clone() })
    }

    pub fn set_tool_manifest(&mut self, m: &ToolManifest) {
        let text = |key, value: &String| (key, value.clone(), value.is_empty());
        let number = |key, value: u32| (key, value.to_string(), value == 0);
        let flag = |key, value: bool| (key, u32::from(value).to_string(), !value);
        let fields = [
            number("version", m.version),
            text("commandline", &m.commandline),
            text("commandline_waitforexitandrun", &m.commandline_waitforexitandrun),
            text("commandline_getnativepath", &m.commandline_getnativepath),
            text("commandline_getcompatpath", &m.commandline_getcompatpath),
            number("require_tool_appid", m.require_tool_appid),
            flag("use_sessions", m.use_sessions),
            flag("use_tool_subprocess_reaper", m.use_tool_subprocess_reaper),
            text("compatmanager_layer_name", &m.compatmanager_layer_name),
            number("filter_exclusive_priority", m.filter_exclusive_priority),
            flag("unlisted", m.unlisted),
        ];
        let mut map = m.source.clone();
        for (key, value, default) in fields {
            if !default || map.get(key).is_some() {
                map.set(key, Value::String(value));
            }
        }
        self.set("manifest", Value::Map(map));
    }

    pub fn app_build(&self) -> Option<AppBuild> {
        let Some(Value::Map(map)) = self.get("appbuild") else { return None };
        let text = |key| if let Some(Value::String(text)) = map.get(key) { text.clone() } else { String::new() };
        let [desc, content_root, build_output, set_live, local] = ["desc", "contentroot", "buildoutput", "setlive", "local"].map(text);
        let [app_id, preview, verbose, no_baseline] = ["appid", "preview", "verbose", "nobaseline"].map(|key| text(key).trim().parse::<u32>().unwrap_or(0));
        let [preview, verbose, no_baseline] = [preview, verbose, no_baseline].map(|flag| flag != 0);
        let depots = if let Some(Value::Map(depots)) = map.get("depots") { depots.0.iter().filter_map(|(id, file)| if let (Ok(depot_id), Value::String(file)) = (id.trim().parse(), file) { Some(AppBuildDepot { depot_id, file: file.clone() }) } else { None }).collect() } else { Vec::new() };
        Some(AppBuild { app_id, desc, content_root, build_output, set_live, local, preview, verbose, no_baseline, depots, source: map.clone() })
    }

    pub fn set_app_build(&mut self, app: &AppBuild) {
        let text = |key, value: &String| (key, value.clone(), value.is_empty());
        let flag = |key, value: bool| (key, u32::from(value).to_string(), !value);
        let fields = [
            ("appid", app.app_id.to_string(), app.app_id == 0),
            text("desc", &app.desc),
            text("contentroot", &app.content_root),
            text("buildoutput", &app.build_output),
            text("setlive", &app.set_live),
            text("local", &app.local),
            flag("preview", app.preview),
            flag("verbose", app.verbose),
            flag("nobaseline", app.no_baseline),
        ];
        let mut map = app.source.clone();
        for (key, value, default) in fields {
            if !default || map.get(key).is_some() {
                map.set(key, Value::String(value));
            }
        }
        let mut typed = app.depots.iter().map(|depot| (depot.depot_id.to_string(), Value::String(depot.file.clone())));
        let mut depots: Vec<(String, Value)> =
            if let Some(Value::Map(depots)) = map.get("depots") { depots.0.iter().filter_map(|(id, file)| if id.trim().parse::<u32>().is_ok() && matches!(file, Value::String(_)) { typed.next() } else { Some((id.clone(), file.clone())) }).collect() } else { Vec::new() };
        depots.extend(typed);
        if !depots.is_empty() || map.get("depots").is_some() {
            map.set("depots", Value::Map(Vdf(depots)));
        }
        self.set("appbuild", Value::Map(map));
    }

    pub fn depot_build(&self) -> Option<DepotBuild> {
        let Some(Value::Map(map)) = self.get("DepotBuildConfig") else { return None };
        let text = |map: &Vdf, key| if let Some(Value::String(text)) = map.get(key) { text.clone() } else { String::new() };
        let entries = |name: &'static str| map.0.iter().filter(move |(key, _)| key.eq_ignore_ascii_case(name)).map(|(_, value)| value);
        let maps = |name| entries(name).filter_map(|value| if let Value::Map(map) = value { Some(map) } else { None });
        Some(DepotBuild {
            depot_id: text(map, "DepotID").trim().parse().unwrap_or(0),
            content_root: text(map, "ContentRoot"),
            install_script: text(map, "InstallScript"),
            file_mappings: maps("FileMapping").map(|mapping| FileMapping { local_path: text(mapping, "LocalPath"), depot_path: text(mapping, "DepotPath"), recursive: text(mapping, "recursive").trim().parse::<u32>().unwrap_or(0) != 0, source: mapping.clone() }).collect(),
            file_exclusions: entries("FileExclusion").filter_map(|value| if let Value::String(text) = value { Some(text.clone()) } else { None }).collect(),
            file_properties: maps("FileProperties").map(|property| FileProperties { local_path: text(property, "LocalPath"), attributes: text(property, "Attributes"), source: property.clone() }).collect(),
            source: map.clone(),
        })
    }

    pub fn set_depot_build(&mut self, depot: &DepotBuild) {
        let apply = |mut map: Vdf, fields: Vec<(&str, String, bool)>| {
            for (key, value, default) in fields {
                if !default || map.get(key).is_some() {
                    map.set(key, Value::String(value));
                }
            }
            map
        };
        let text = |key, value: &String| (key, value.clone(), value.is_empty());
        let mut mappings = depot.file_mappings.iter().map(|mapping| Value::Map(apply(mapping.source.clone(), vec![text("LocalPath", &mapping.local_path), text("DepotPath", &mapping.depot_path), ("recursive", u32::from(mapping.recursive).to_string(), !mapping.recursive)])));
        let mut exclusions = depot.file_exclusions.iter().map(|exclusion| Value::String(exclusion.clone()));
        let mut properties = depot.file_properties.iter().map(|property| Value::Map(apply(property.source.clone(), vec![text("LocalPath", &property.local_path), text("Attributes", &property.attributes)])));
        let mut map = apply(depot.source.clone(), vec![("DepotID", depot.depot_id.to_string(), depot.depot_id == 0), text("ContentRoot", &depot.content_root), text("InstallScript", &depot.install_script)]);
        map.0 = map
            .0
            .into_iter()
            .filter_map(|(key, value)| match key.to_ascii_lowercase().as_str() {
                "filemapping" => mappings.next().map(|value| (key, value)),
                "fileexclusion" => exclusions.next().map(|value| (key, value)),
                "fileproperties" => properties.next().map(|value| (key, value)),
                _ => Some((key, value)),
            })
            .collect();
        map.0.extend(mappings.map(|value| ("FileMapping".to_owned(), value)).chain(exclusions.map(|value| ("FileExclusion".to_owned(), value))).chain(properties.map(|value| ("FileProperties".to_owned(), value))));
        self.set("DepotBuildConfig", Value::Map(map));
    }
}

impl VdfParser {
    pub fn new(path: impl AsRef<Path>, binary_mode: bool, async_mode: bool) -> VdfParser { VdfParser { path: path.as_ref().to_path_buf(), binary_mode, async_mode } }

    pub async fn read(&self) -> Result<Vdf> {
        let data = io!(self, read(&self.path))?;
        let parsed = if self.binary_mode { parse_binary(&data) } else { std::str::from_utf8(&data).map_err(|error| error.to_string()).and_then(parse_text) };
        parsed.map_err(|message| FischlError::Io { path: self.path.clone(), error: std::io::Error::new(ErrorKind::InvalidData, message) })
    }

    pub async fn write(&self, vdf: &Vdf) -> Result<()> {
        let mut data = Vec::new();
        if self.binary_mode {
            write_binary(vdf, &mut data).map_err(|message| FischlError::Io { path: self.path.clone(), error: std::io::Error::new(ErrorKind::InvalidInput, message) })?
        } else {
            write_text(vdf, 0, &mut data)
        }
        let mut temp = self.path.clone().into_os_string();
        temp.push(".tmp");
        let temp = PathBuf::from(temp);
        let written = if self.async_mode {
            async {
                let mut file = tokio::fs::File::create(&temp).await?;
                file.write_all(&data).await?;
                file.sync_all().await
            }
            .await
        } else {
            std::fs::File::create(&temp).and_then(|mut file| file.write_all(&data).and_then(|()| file.sync_all()))
        };
        let result = match written {
            Ok(()) => io!(self, rename(&temp, &self.path)),
            Err(error) => Err(FischlError::Io { path: temp.clone(), error }),
        };
        if result.is_err() {
            let _ = io!(self, remove_file(&temp));
        }
        result
    }
}

fn parse_binary(data: &[u8]) -> std::result::Result<Vdf, String> {
    let take = |pos: &mut usize, length: usize| -> std::result::Result<u64, String> {
        let bytes = data.get(*pos..*pos + length).ok_or_else(|| format!("unexpected end of data at offset {pos}"))?;
        *pos += length;
        Ok(bytes.iter().rev().fold(0, |number, byte| (number << 8) | u64::from(*byte)))
    };
    let cstring = |pos: &mut usize| -> std::result::Result<String, String> {
        let start = *pos;
        let length = data[start..].iter().position(|&byte| byte == 0).ok_or_else(|| format!("unterminated string at offset {start}"))?;
        *pos += length + 1;
        String::from_utf8(data[start..start + length].to_vec()).map_err(|_| format!("string at offset {start} is not utf-8"))
    };
    let (mut pos, mut stack) = (0, vec![(String::new(), Vdf::default())]);
    loop {
        let kind = take(&mut pos, 1)?;
        if kind == 0x08 {
            let (key, map) = stack.pop().unwrap_or_default();
            match stack.last_mut() {
                Some((_, parent)) => parent.0.push((key, Value::Map(map))),
                None if pos == data.len() => return Ok(map),
                None => return Err(format!("trailing data at offset {pos}")),
            }
            continue;
        }
        let key = cstring(&mut pos)?;
        let value = match kind {
            0x00 => {
                stack.push((key, Vdf::default()));
                continue;
            }
            0x01 => Value::String(cstring(&mut pos)?),
            0x02 => Value::Int32(take(&mut pos, 4)? as u32 as i32),
            0x03 => Value::Float32(f32::from_bits(take(&mut pos, 4)? as u32)),
            0x04 => Value::Pointer(take(&mut pos, 4)? as u32 as i32),
            0x05 => {
                let (start, mut units) = (pos, Vec::new());
                while let unit @ 1.. = take(&mut pos, 2)? {
                    units.push(unit as u16);
                }
                Value::WideString(String::from_utf16(&units).map_err(|_| format!("wide string at offset {start} is not utf-16"))?)
            }
            0x06 => Value::Color(take(&mut pos, 4)? as u32 as i32),
            0x07 => Value::UInt64(take(&mut pos, 8)?),
            0x0A => Value::Int64(take(&mut pos, 8)? as i64),
            _ => return Err(format!("unknown type 0x{kind:02x} at offset {}", pos - 1)),
        };
        if let Some((_, map)) = stack.last_mut() {
            map.0.push((key, value));
        }
    }
}

fn write_binary(map: &Vdf, out: &mut Vec<u8>) -> std::result::Result<(), String> {
    let cstring = |text: &str| if text.contains('\0') { Err(format!("{text:?} contains a NUL character")) } else { Ok(text.bytes().chain([0]).collect::<Vec<u8>>()) };
    for (key, value) in &map.0 {
        let (kind, payload) = match value {
            Value::Map(child) => {
                let mut payload = Vec::new();
                write_binary(child, &mut payload)?;
                (0x00, payload)
            }
            Value::String(text) => (0x01, cstring(text)?),
            Value::Int32(number) => (0x02, number.to_le_bytes().to_vec()),
            Value::Float32(number) => (0x03, number.to_le_bytes().to_vec()),
            Value::Pointer(number) => (0x04, number.to_le_bytes().to_vec()),
            Value::WideString(text) if text.contains('\0') => return Err(format!("{text:?} contains a NUL character")),
            Value::WideString(text) => (0x05, text.encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect()),
            Value::Color(number) => (0x06, number.to_le_bytes().to_vec()),
            Value::UInt64(number) => (0x07, number.to_le_bytes().to_vec()),
            Value::Int64(number) => (0x0A, number.to_le_bytes().to_vec()),
        };
        out.push(kind);
        out.extend(cstring(key)?);
        out.extend(payload);
    }
    out.push(0x08);
    Ok(())
}

fn parse_text(src: &str) -> std::result::Result<Vdf, String> {
    let src = src.strip_prefix('\u{feff}').unwrap_or(src);
    let next = |pos: &mut usize| -> std::result::Result<Option<(String, bool)>, String> {
        loop {
            let rest = &src[*pos..];
            match rest.as_bytes().first() {
                None => return Ok(None),
                Some(b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c) => *pos += 1,
                Some(b'/') if rest.starts_with("//") => *pos += rest.find('\n').unwrap_or(rest.len()),
                Some(b'[') => *pos += rest.find(']').ok_or_else(|| format!("unterminated conditional at byte {pos}"))? + 1,
                Some(b'"') => {
                    let (mut out, mut chars) = (String::new(), rest[1..].char_indices());
                    while let Some((index, c)) = chars.next() {
                        match (c, if c == '\\' { chars.next().map(|(_, c)| c) } else { None }) {
                            ('"', _) => {
                                *pos += index + 2;
                                return Ok(Some((out, true)));
                            }
                            ('\\', Some('n')) => out.push('\n'),
                            ('\\', Some('t')) => out.push('\t'),
                            ('\\', Some(escaped @ ('\\' | '"'))) => out.push(escaped),
                            ('\\', Some(other)) => out.extend(['\\', other]),
                            (c, _) => out.push(c),
                        }
                    }
                    return Err(format!("unterminated string at byte {pos}"));
                }
                Some(byte) => {
                    let length = if matches!(byte, b'{' | b'}') { 1 } else { rest.find([' ', '\t', '\n', '\r', '\x0b', '\x0c', '"', '{', '}']).unwrap_or(rest.len()) };
                    *pos += length;
                    return Ok(Some((rest[..length].to_owned(), false)));
                }
            }
        }
    };
    let (mut pos, mut stack) = (0, vec![(String::new(), Vdf::default())]);
    while let Some((key, quoted)) = next(&mut pos)? {
        if !quoted && key == "}" && stack.len() > 1 {
            let (key, map) = stack.pop().unwrap_or_default();
            if let Some((_, parent)) = stack.last_mut() {
                parent.0.push((key, Value::Map(map)));
            }
            continue;
        }
        if !quoted && (key == "{" || key == "}") {
            return Err(format!("expected a key at byte {pos}"));
        }
        let value = match next(&mut pos)? {
            Some((brace, false)) if brace == "{" => {
                stack.push((key, Vdf::default()));
                continue;
            }
            Some((value, quoted)) if quoted || value != "}" => value,
            _ => return Err(format!("expected a value at byte {pos}")),
        };
        if (quoted || !(key.eq_ignore_ascii_case("#base") || key.eq_ignore_ascii_case("#include")))
            && let Some((_, map)) = stack.last_mut()
        {
            map.0.push((key, Value::String(value)));
        }
    }
    match stack.pop() {
        Some((_, map)) if stack.is_empty() => Ok(map),
        _ => Err("missing closing brace".to_owned()),
    }
}

fn write_text(map: &Vdf, depth: usize, out: &mut Vec<u8>) {
    let quote = |text: &str| format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n").replace('\t', "\\t"));
    let indent = "\t".repeat(depth);
    for (key, value) in &map.0 {
        let text = match value {
            Value::Map(child) => {
                out.extend(format!("{indent}{}\n{indent}{{\n", quote(key)).bytes());
                write_text(child, depth + 1, out);
                out.extend(format!("{indent}}}\n").bytes());
                continue;
            }
            Value::String(text) | Value::WideString(text) => text.clone(),
            Value::Int32(number) | Value::Pointer(number) | Value::Color(number) => number.to_string(),
            Value::Float32(number) => number.to_string(),
            Value::UInt64(number) => number.to_string(),
            Value::Int64(number) => number.to_string(),
        };
        out.extend(format!("{indent}{}\t\t{}\n", quote(key), quote(&text)).bytes());
    }
}
