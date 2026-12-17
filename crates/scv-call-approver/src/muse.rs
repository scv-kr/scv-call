//! muse.ai page scripts. Selectors follow homieyangg/muse-auto-approve
//! `content.js` and the live captures of 2026-12-16:
//! - inline and panel cards: `[data-testid="hatch-inline-approval-card"]`
//!   (`data-hatch-approval-surface="panel"` for side-chat work);
//! - side-chat requests first show a background surface
//!   (`data-hatch-background-approval-surface="true"`, "A task needs
//!   review") whose `chat_background_approval_review` button opens the panel;
//! - details are `<dl><dt>label</dt><dd>value</dd>` pairs.

const COLLECT: &str = r#"
const norm = s => (s || '').replace(/\r/g, '');
const label = b => (b.innerText || b.getAttribute('aria-label') || '').trim();
const usable = b => b && !b.disabled && b.getAttribute('aria-disabled') !== 'true';
const collect = () => [...document.querySelectorAll('[data-testid="hatch-inline-approval-card"]')]
  .filter(c => c.getAttribute('data-hatch-background-approval-surface') !== 'true')
  .map((el, i) => ({ index: i, el, text: norm(el.innerText) }));
"#;

/// Returns `{url, login, opened_review, cards: [{index, text, fields}]}`.
/// Opens a waiting background request and expands collapsed details so a
/// later scan sees them; it never approves anything.
pub fn scan_script() -> String {
    format!(
        r#"(() => {{{COLLECT}
  let opened_review = false;
  if (!collect().length) {{
    const review = document.querySelector('[data-hatch-background-approval-surface="true"] [data-pel-click="chat_background_approval_review"]');
    if (usable(review)) {{ review.click(); opened_review = true; }}
  }}
  const items = collect();
  for (const it of items) {{
    for (const b of it.el.querySelectorAll('button,[role="button"]')) {{
      const t = label(b);
      if (t === 'Show details' || t === '상세 정보 보기') b.click();
    }}
  }}
  const text = document.body ? document.body.innerText : '';
  const login = !!document.querySelector('input[type="password"]')
    || /Mobile number or email|휴대폰 번호 또는 이메일/.test(text);
  return {{ url: location.href, login, opened_review, cards: items.map(it => ({{
    index: it.index,
    text: it.text,
    fields: [...it.el.querySelectorAll('dt')].map(dt => {{
      const dd = dt.nextElementSibling;
      return [norm(dt.innerText).trim(), dd && dd.tagName === 'DD' ? norm(dd.innerText) : null];
    }}),
  }})) }};
}})()"#
    )
}

/// Clicks the one-time Allow of card `index` only if its text still equals
/// `expected`. Never clicks "Always allow". Returns `clicked:<label>`,
/// `gone`, `changed`, `no_button` or `unexpected_button:<label>`.
pub fn click_script(index: i64, expected: &str) -> String {
    let expected = serde_json::to_string(expected).expect("string serializes");
    format!(
        r#"((index, expected) => {{{COLLECT}
  const it = collect().find(x => x.index === index);
  if (!it) return 'gone';
  if (it.text !== expected) return 'changed';
  const buttons = [...it.el.querySelectorAll('button,[role="button"]')].filter(usable);
  let target = buttons.find(b => /^(Allow once|한 번 허용)$/.test(label(b)));
  if (!target) {{
    const primary = it.el.querySelector('[data-hatch-approval-primary-action="true"]');
    if (usable(primary)) target = primary;
  }}
  if (!target) {{
    const allow = buttons.filter(b => label(b) === 'Allow' || label(b) === '허용');
    if (allow.length === 1) target = allow[0];
  }}
  if (!target) return 'no_button';
  const l = label(target);
  if (!/^(Allow|Allow once|허용|한 번 허용)$/.test(l)) return 'unexpected_button:' + l.slice(0, 40);
  target.click();
  return 'clicked:' + l.slice(0, 40);
}})({index}, {expected})"#
    )
}

/// An `https` page on muse.ai or a subdomain, parsed the way the browser
/// parses it (a backslash is a path separator), with no credentials and the
/// default port.
pub fn is_site_url(url: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(url) else {
        return false;
    };
    let host = url.host_str().unwrap_or_default();
    url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && url.port().is_none()
        && (host == "muse.ai" || host.ends_with(".muse.ai"))
}

#[cfg(test)]
#[path = "muse_tests.rs"]
mod tests;
