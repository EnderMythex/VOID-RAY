## Downloads

| Platform | File |
|---|---|
| Windows 10/11 | `VoidRay-win-x64.exe` |
| Android (most phones), recommended | `VoidRay-android-arm64-v8a.apk` |
| Android (all devices) | `VoidRay-android-universal.apk` |
| Google Play version, for Play Console only (can't be installed directly) | `VoidRay-android-play-store.aab` |

## What's new

- **Faster browsing on both apps:** HTTP/3 (QUIC) is no longer sent through the tunnel, where it was slower than regular HTTPS. Browsers, YouTube and apps switch to HTTPS right away. Games aren't affected.
- **Android: DNS over HTTPS.** Lookups go through one kept-alive encrypted connection instead of one exchange per request: pages start loading sooner.
- **Android: the theme and language switches slide** to the new choice, like on PC.
- **Updated engines:** Xray 26.11.9 on Windows (26.12.2 build on Android) and sing-box 1.14.8.
- **Security:**
  - On Windows, the engines are now pinned versions, and each download is checked against its SHA-256 fingerprint before it is installed.
  - Updated components with known vulnerabilities (zip extraction, cookie encryption, URL parsing).
