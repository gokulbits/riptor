# Third-party software shipped with Riptor

## OpenVPN Community (Windows setup only)

The Windows setup (`Riptor_*_x64-setup.exe`) contains the unmodified,
officially signed OpenVPN Community installer, version 2.7.8-I001, and runs it
so the VPN tab works out of the box. Riptor does not link to or modify
OpenVPN; it starts OpenVPN as a separate program.

- License: GNU General Public License version 2, with OpenVPN's OpenSSL linking
  exception. The full license text:
  https://github.com/OpenVPN/openvpn/blob/v2.7.8/COPYING
- Source code: https://github.com/OpenVPN/openvpn/tree/v2.7.8 and the Windows
  installer sources at https://github.com/OpenVPN/openvpn-build
- Original download: https://swupdate.openvpn.net/community/releases/OpenVPN-2.7.8-I001-amd64.msi
  (SHA-256 `1ea61a3056905b90607d4b0f084c04e5cf3043e07cf192d9cd44b0474f29cc49`)

OpenVPN is installed as its own program (it appears in Windows' installed
apps) and stays installed if Riptor is removed.

On Linux, OpenVPN comes from the distribution's own `openvpn` package, which
the `.deb` and `.rpm` packages depend on. The Docker image installs Debian's
`openvpn` and `wireguard-tools` packages unchanged; their licenses and sources
are in the image under `/usr/share/doc` and in Debian's archive.

## Python (Windows setup only)

The Windows setup installs the official python.org "embeddable package",
version 3.14.10 (x64), unmodified, into Riptor's install folder
(`python\`). Riptor uses it only to run search plugins, isolated (`-I`,
cleared environment, time and output limits). It is not added to PATH and does
not affect any other Python on the computer.

- License: Python Software Foundation License Version 2
  (https://docs.python.org/3/license.html); the license text is also inside
  the install folder as `python\LICENSE.txt`.
- Original download: https://www.python.org/ftp/python/3.14.10/python-3.14.10-embed-amd64.zip
  (SHA-256 pinned in `crates/riptor-search/src/pyembed.rs`)

On Linux, the `.deb` and `.rpm` packages depend on the distribution's
`python3` (and `bubblewrap`, which sandboxes plugins).

## DB-IP country data (downloaded only when turned on)

When "Show peer countries" is on, Riptor downloads the free "IP to Country
Lite" list from https://db-ip.com and keeps it in its data folder. It is not
shipped with Riptor.

- Attribution: IP geolocation by DB-IP (https://db-ip.com)
- License: Creative Commons Attribution 4.0 International
  (https://creativecommons.org/licenses/by/4.0/)

## Country flags

The flags next to peers are the SVGs of the `country-flag-icons` package
(https://gitlab.com/catamphetamine/country-flag-icons), built into the app.

- License: MIT. Copyright (c) 2020 @catamphetamine. Permission is hereby
  granted, free of charge, to any person obtaining a copy of this software and
  associated documentation files (the 'Software'), to deal in the Software
  without restriction, including without limitation the rights to use, copy,
  modify, merge, publish, distribute, sublicense, and/or sell copies of the
  Software, and to permit persons to whom the Software is furnished to do so,
  subject to the following conditions: The above copyright notice and this
  permission notice shall be included in all copies or substantial portions of
  the Software. THE SOFTWARE IS PROVIDED 'AS IS', WITHOUT WARRANTY OF ANY KIND,
  EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF
  MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO
  EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES
  OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE,
  ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER
  DEALINGS IN THE SOFTWARE.
