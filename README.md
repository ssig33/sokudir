# sokudir

An ultimately fast, keyboard-driven file manager for Wayland.

- Fast: no animations, a million files in one directory are no problem, and listings appear while they are still being read.
- vim keys throughout. The input method is only on while you type into a prompt.
- SMB built in, without mounting. Files on a server open in any program and are fetched as they are read.
- Nothing is ever overwritten. A taken name gets a number: `report (2).pdf`.
- English and Japanese, chosen by the locale.
- Almost nothing to configure.
- Wayland only.

## Usage

```
sokudir [DIRECTORY | FILE | smb://[USER@]HOST[/SHARE[/PATH]]]
```

`g?` or `F1` shows the keys.

| Key | Action |
| --- | --- |
| `j` `k` | down, up (takes a count: `10j`) |
| `Ctrl-d` `Ctrl-u` `Ctrl-f` `Ctrl-b` | half page, full page |
| `gg` `G` `H` `M` `L` | first, last; top, middle, bottom of the window |
| `l` `Enter` / `h` `-` `Backspace` | open / parent directory |
| `Ctrl-o` `Ctrl-i` | back, forward |
| `~` / `gs` | home / SMB servers |
| `/` `?` `n` `N` | search |
| `f` | filter the list |
| `Space` / `v` / `Esc` | select / visual mode / clear |
| `y` `yy` / `d` `dd` / `p` | yank / cut / paste, also from and to other programs |
| `Y` | yank the path as text |
| `x` / `X` | trash / delete permanently |
| `r` `cw` / `o` | rename / new file, or directory if the name ends with `/` |
| `sn` `ss` `st` `se` | sort by name, size, time, type; again to reverse |
| `.` | show or hide hidden files |
| `m` + letter / `'` + letter | set a mark / jump to it |
| `:` | go to a path or an `smb://` address, or run a command; `Tab` completes |
| `Ctrl-l` | edit the current path |
| `R` / `Ctrl-c` | reload / cancel running jobs |
| `Ctrl-n` / `q` `ZZ` | new window / quit |

Commands: `:cd`, `:mkdir`, `:touch`, `:open COMMAND [ARGUMENT...]`, `:sort name|size|time|type`, `:hidden`, `:q`.

`:open` runs the command with the selected files, or the file under the cursor, as its last arguments: `:open mpv --loop`.

Searching and filtering ignore case unless the pattern has an upper-case letter.

Closing the window does not stop copies that are still running.

## SMB

Go to `smb://host/share` with `:`. If the server wants a login, sokudir asks for it and remembers it until it quits. Servers in the configuration log in by themselves and are listed under `gs`.

Servers have no trash, so `x` deletes permanently there, after asking.

Files on a server open through a read-only FUSE mount, which needs `fusermount3`. The mount goes away when no program has used it for ten seconds after the window was closed.

## Configuration

`$XDG_CONFIG_HOME/sokudir/config` (usually `~/.config/sokudir/config`). Every line is optional; these are the defaults, except for `smb`.

```
font = sans-serif
font_size = 14
# dark or light
theme = dark
hidden = false
# name, size, time or type
sort = name
# May be repeated. For a domain account: smb://DOMAIN;user:password@host
smb = smb://user:password@host
```

## Building

```
cargo build --release
```

Needs only rustup and a C linker. The binary links to nothing but the C library; at run time it uses `fc-match` (fontconfig) to find fonts and `xdg-open` to open files.

### Reproducible builds

```
./build-release.sh
```

Needs Docker. Writes `dist/sokudir` and prints its SHA-256, which is the same for the same source on every machine: the toolchain image is pinned by digest and the dependencies by `Cargo.lock`.

## Measuring

`SOKUDIR_PERF=1` prints how long startup and every frame take to stderr.

## License

WTFPL
