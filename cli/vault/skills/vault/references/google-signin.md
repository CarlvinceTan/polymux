# Signing in where headless browsers are blocked (Google)

Use this route only when the task explicitly needs a separate desktop browser session.
Google can reject headless Playwright ("This browser or app may not be secure").
On the unattended Mac named in the machine facts, use a Safari window there
through SSH (see `context`). Its session stays in that Safari.

- Check `context windows Safari --host HOST`. If needed, use Cua's `launch_app` with `bundle_id` `com.apple.Safari` on that Mac. Only close it if you started it.
- Identify your own window by PID and title. Use `ladder type --host HOST` on the unique address field with `--text https://accounts.google.com/ --enter`. Verify on a fresh read. If Safari requires physical input or activation, use it only on the unattended Mac (machine facts) as the instructions authorise.
- If appropriate, try reCAPTCHA at most twice, respecting any lower [attempt budget](accounts.md#sign-in-rules).
  If still blocked, hand off with `open vnc://cvmini`, the exact Safari tab and what to click. After it, Google shows the
  password page; "Forgot password?" > "Try another way" > code to the recovery phone (`recent-codes`; the
  wiki profile has the number) > forced password reset, saved with `accounts put`.
- Export a Google Doc by typing `.../export?format=txt` in the address bar (click the `AXTextField` of the
  toolbar's address field, replace its value, and press Return); it lands in `~/Downloads` on that Mac.
