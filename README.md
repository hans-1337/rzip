# rzip

Packs and unpacks archives. A window like in 7-Zip or WinRAR, a command for the terminal, written in
Rust and using all cores of the processor.

![An archive in rzip](docs/rzip.png)

## Formats

| | |
| --- | --- |
| Pack and unpack | zip, 7z, tar.zst, tar.gz, tar.xz, tar.bz2, tar.lz4, tar.br, tar, gz, zst, xz, bz2, lz4 |
| Only unpack | rar, iso, cab, lha, deb, rpm, cpio, ar, xar, warc, jar, apk, epub, docx and more |

zip and 7z with a password (AES-256) work both ways. RAR can only be unpacked, as nobody else is
allowed to make programs that pack it. The formats after rar are read by `libarchive`, which nearly every
Linux has.

## Fast

231 MB in 4890 files (the sources of a program with its libraries), on a laptop from 2018 with 4 cores:

| | rzip | bsdtar | GNU tar |
| --- | --- | --- | --- |
| Pack zip | **2.8 s** | 12.6 s | |
| Unpack zip | **0.6 s** | 2.9 s | |
| Pack tar.zst | 2.3 s (18 MB) | | **1.6 s** (22 MB) |
| Unpack tar.zst | **1.0 s** | | 1.3 s |
| Unpack 7z | **1.7 s** | 3.9 s | |

## Install

On an up-to-date Arch Linux with `libxkbcommon`, there is nothing to build:

```bash
curl -LO https://github.com/hans-1337/rzip/releases/latest/download/rzip-x86_64.tar.gz
curl -LO https://github.com/hans-1337/rzip/releases/latest/download/SHA256SUMS
sha256sum -c SHA256SUMS && tar -xzf rzip-x86_64.tar.gz
./rzip-x86_64/install.sh
```

To build it yourself, you need [Rust](https://rustup.rs), a C and C++ compiler and `libxkbcommon`:

```bash
git clone https://github.com/hans-1337/rzip
cd rzip
./install.sh
```

`PREFIX=~/.local ./install.sh` installs it only for you, and `./install.sh --uninstall` removes it.

## In the window

Open an archive or a folder, look into archives without unpacking them.
`Ctrl+E` unpacks, `Ctrl+N` packs, `Ctrl+V` adds copied files, `Delete` removes files from a zip, `Ctrl+T` tests whether everything is
all right. `Ctrl+comma` opens the settings with all shortcuts, the usual format and the number of cores.

## In the terminal

```
rzip a photos.zip Photos/        packs
rzip a -f 7z -l 9 -p backup.7z Documents/
rzip x photos.zip                unpacks, into a folder if it needs one
rzip x photos.zip Photos/a.jpg   only one file
rzip l photos.zip                lists
rzip t photos.zip                tests
rzip d photos.zip Photos/a.jpg   removes
rzip formats                     shows all formats
```

GPL-3.0-only
