# fischl-rs

Library to handle game downloads and compatibility setups plus various helper utilities

<!-- TOC -->
* [fischl-rs](#fischl-rs)
    * [Installing](#installing)
    * [Usage](#usage)
    * [Contributing](#contributing)
<!-- TOC -->

## Installing

```toml
[dependencies]
fischl = { git = "https://github.com/TwintailTeam/fischl-rs", branch = "master" }
```

## Usage

Game management:

```rust
use fischl::games::{GameDownloader, GameDownloadOptions};
use fischl::games::sophon::Sophon;

let downloader = GameDownloader::new(GameDownloadOptions { game_path: "/games/genshin".into(), ..Default::default() });
let failed = downloader.download(&Sophon { manifest_url, chunk_base, version }).await?;
```

Runner:

```rust
use fischl::packages::compat::download_runner;

download_runner(url, dest, "sha256:<hash>".into(), true, |_, _, _, _| {}, |_, _| {}).await?;
```

File management:

```rust
use fischl::utils::files::FileManager;

let files = FileManager::new("/games/genshin", &["mods/"], false, true, true)?;
files.remove("mods/").await?;
```

VDF parsing:

```rust
use fischl::utils::vdf_parser::{Shortcut, VdfParser, shortcut_id};

let parser = VdfParser::new("/home/user/.steam/steam/userdata/123/config/shortcuts.vdf", true, true);
let mut vdf = parser.read().await?;
let mut shortcuts = vdf.shortcuts();
let (exe, app_name) = ("\"/games/genshin/launch.sh\"".to_owned(), "Genshin Impact".to_owned());
shortcuts.push(Shortcut { app_id: shortcut_id(&exe, &app_name), app_name, exe, ..Default::default() });
vdf.set_shortcuts(&shortcuts);
parser.write(&vdf).await?;
```

## Contributing

Feel free to open issues and pull requests for fixes and related issues, they will be addressed in order of priority that maintainers choose!
