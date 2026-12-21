# tesserula

Signs in to YouTube in a fresh Chromium profile and saves the session cookies in the Netscape `cookies.txt` format that yt-dlp reads. The browser window is shown on a web page, so the sign-in works on a server with no display. The profile is deleted when the browser closes.

## Requirements

- Chromium. Google refuses sign-in in headless mode, so the browser runs in a window.
- `Xvfb`, the virtual screen for that window, when `DISPLAY` is not set.

## Command line

```
tesserula login --chromium PATH --out FILE [--listen ADDR] [--no-sandbox]
tesserula check --cookies FILE [--user-agent UA]
```

`login` prints the address of the sign-in page, `http://127.0.0.1:27431/<token>/` by default, and writes the cookies to `FILE` after the sign-in. `--listen` accepts loopback addresses only, and other hosts reach the page through an SSH tunnel:

```
ssh -L 27431:127.0.0.1:27431 server
```

`--no-sandbox` turns off the Chromium sandbox, which Docker's default seccomp profile does not allow.

`check` asks `https://www.youtube.com/account` whether the cookies are still signed in. It exits with 0 for a live session, 1 for a signed-out one and 3 for any other answer.

## Library

`SignIn` starts the browser, `RemoteSignIn` serves the sign-in page, `Jar` reads and writes `cookies.txt`, and `check` tests a session. The command line in `src/main.rs` puts them together.

## License

MIT
