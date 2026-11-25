# Dokany licence texts

On Windows chonkfs uses the Dokany library (`dokan2.dll`), which is licensed under the GNU Lesser General Public License v3.

## What chonkfs uses, and where

- **At run time.** `chonkfs mount` loads the `dokan2.dll` that Dokany's own installer put in `C:\Windows\System32` and talks to Dokany's kernel driver (`Dokan2`). chonkfs ships no part of Dokany: it does not contain, copy or modify the DLL, the driver or the installer. Dokany 2.3.1 (build 2.3.1.1000) is the only version it has been tested with.
- **At build time.** The C shim `crates/chonkfs-mount-dokany/csrc/dokany_shim.c` is compiled against Dokany's header `dokan.h` (and `fileinfo.h` and `public.h` beside it), taken from the Dokany development files installed on the build machine. Those headers are not in this repository. Without them chonkfs builds a stub whose `mount` reports that Dokany is unavailable.
- **Not used:** the `dokan` Rust crates, and Dokany's samples. `chonkfs eject` names Dokany's `dokanctl` tool in one hint for a drive left behind; chonkfs does not run it or ship it. chonkfs's own code is under MIT OR Apache-2.0 (`LICENSE-MIT`, `LICENSE-APACHE`).

## Copyright notice of the library

Quoted from the header of `dokan.h` in the installed Dokany 2.3.1 development files:

```
Dokan : user-mode file system library for Windows

Copyright (C) 2020 - 2025 Google, Inc.
Copyright (C) 2015 - 2019 Adrien J. <liryna.stark@gmail.com> and Maxime C. <maxime@islog.com>
Copyright (C) 2007 - 2011 Hiroki Asakawa <info@dokan-dev.net>

http://dokan-dev.github.io

This program is free software; you can redistribute it and/or modify it under
the terms of the GNU Lesser General Public License as published by the Free
Software Foundation; either version 3 of the License, or (at your option) any
later version.
```

## The texts

| File | What it is | SHA-256 |
|---|---|---|
| `LGPL-3.0.txt` | `license.lgpl.txt` from the Dokany 2.3.1 installation (`C:\Program Files\Dokan\DokanLibrary-2.3.1\`), copied byte for byte (it has CRLF line endings) | `319917F5CCD09878DB6F67C9A77DEE846055644CA49EB535628B9E020A87261E` |
| `GPL-3.0.txt` | The GNU General Public License v3 text, downloaded from <https://www.gnu.org/licenses/gpl-3.0.txt> on 2026-11-25 (the LGPL v3 refers to it; Dokany's installation ships no copy) | `3972DC9744F6499F0F9B2DBF76696F2AE7AD8AF9B23DDE66D6AF86C9DFB36986` |

Check them with `shasum -a 256 licenses/dokany/*.txt` (macOS, Linux) or `Get-FileHash -Algorithm SHA256 licenses\dokany\*.txt` (Windows).

This directory records what chonkfs uses and where the texts are. It is not legal advice and does not say what the licences require of anyone who redistributes chonkfs; the project's own reading of the terms is recorded in `DECISIONS.md` (OS ports M4, P51, and OS ports M6, D93 and P78).
