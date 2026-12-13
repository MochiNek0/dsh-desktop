//! One scrollbar for the whole app: thin, vertical only, and out of sight
//! until something scrolls.
//!
//! Injected into every window (dsh's own pages included) rather than written
//! into each page, so the loading page, dsh's UI and the app's own cards all
//! scroll the same way. What it does:
//!
//! - The bar is 6px and has no track. The horizontal one is gone altogether;
//!   content wider than its box still scrolls with Shift+wheel or a trackpad.
//! - The thumb is transparent until its element scrolls, and fades out again
//!   a moment after the scrolling stops. Hovering where it is shows it too,
//!   so it can still be grabbed and dragged.
//!
//! Showing it is a class put on the element that scrolled, from one passive
//! capture-phase `scroll` listener (scroll events do not bubble, but they do
//! pass the document on the way down). Chromium draws `::-webkit-scrollbar`
//! only for elements whose `scrollbar-width` and `scrollbar-color` are `auto`,
//! so a page that set either would keep the platform's bar: both are put back
//! to `auto` here.

/// The script for `initialization_script`. Safe to run more than once.
pub fn script() -> &'static str {
    r#"(function () {
  if (window.__dshScrollbars) return;
  window.__dshScrollbars = true;

  var css =
    '*{scrollbar-width:auto!important;scrollbar-color:auto!important}' +
    '::-webkit-scrollbar{width:6px;height:0}' +
    '::-webkit-scrollbar-track,::-webkit-scrollbar-corner{background:transparent}' +
    '::-webkit-scrollbar-thumb{border-radius:3px;background:transparent}' +
    '.dsh-scrolling::-webkit-scrollbar-thumb,::-webkit-scrollbar-thumb:hover{background:rgba(128,128,128,.42)}' +
    '::-webkit-scrollbar-thumb:active{background:rgba(128,128,128,.62)}';

  function install() {
    if (document.getElementById('dsh-scrollbars')) return;
    var style = document.createElement('style');
    style.id = 'dsh-scrollbars';
    style.textContent = css;
    (document.head || document.documentElement).appendChild(style);
  }
  if (document.head) install();
  else document.addEventListener('DOMContentLoaded', install, { once: true });

  // How long the bar stays after the last scroll event.
  var LINGER = 800;
  var timers = new WeakMap();
  document.addEventListener('scroll', function (event) {
    var target = event.target === document
      ? document.scrollingElement || document.documentElement
      : event.target;
    if (!target || !target.classList) return;
    target.classList.add('dsh-scrolling');
    clearTimeout(timers.get(target));
    timers.set(target, setTimeout(function () {
      target.classList.remove('dsh-scrolling');
    }, LINGER));
  }, { capture: true, passive: true });
})();"#
}
