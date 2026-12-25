// Runs in every page and frame of a notebook output before the output's own scripts.
(() => {
  const post = (message) =>
    window.webkit.messageHandlers.suzuri.postMessage(JSON.stringify(message));

  // The web view receives every scroll over it. Those that nothing in the page uses
  // are handed back, so that the notebook scrolls when the pointer is over a plot.
  const pageCanScroll = (event) => {
    const vertical = Math.abs(event.deltaY) >= Math.abs(event.deltaX);
    const delta = vertical ? event.deltaY : event.deltaX;
    for (const element of event.composedPath()) {
      if (!(element instanceof Element)) continue;
      const style = getComputedStyle(element);
      const overflow = vertical ? style.overflowY : style.overflowX;
      const isRoot = element === document.scrollingElement;
      if (isRoot ? overflow === "hidden" : !/auto|scroll/.test(overflow)) {
        continue;
      }
      const position = vertical ? element.scrollTop : element.scrollLeft;
      const extent = vertical
        ? element.scrollHeight - element.clientHeight
        : element.scrollWidth - element.clientWidth;
      if (delta > 0 ? position < extent - 1 : position > 0) return true;
    }
    return false;
  };
  window.addEventListener(
    "wheel",
    (event) => {
      if (event.ctrlKey || pageCanScroll(event)) return;
      const scale = event.deltaMode === WheelEvent.DOM_DELTA_PIXEL ? 1 : 16;
      const { deltaX, deltaY } = event;
      // Later listeners may still cancel the event, as a plot that zooms does.
      setTimeout(() => {
        if (event.defaultPrevented) return;
        post({ type: "scroll", x: deltaX * scale, y: deltaY * scale });
      });
    },
    { passive: true },
  );

  // A web view embedded in an app ignores downloads, which is how plots save images.
  const savesFile = (anchor) =>
    anchor.hasAttribute("download") && /^(blob|data):/.test(anchor.href);
  const save = async (anchor) => {
    const name = anchor.download;
    const contents = await (await fetch(anchor.href)).blob();
    const reader = new FileReader();
    reader.onload = () => {
      const data = reader.result.slice(reader.result.indexOf(",") + 1);
      post({ type: "save", name, data });
    };
    reader.readAsDataURL(contents);
  };
  const click = HTMLAnchorElement.prototype.click;
  HTMLAnchorElement.prototype.click = function () {
    if (savesFile(this)) save(this);
    else click.call(this);
  };
  document.addEventListener(
    "click",
    (event) => {
      const anchor = event.target.closest?.("a[download]");
      if (anchor && savesFile(anchor)) {
        event.preventDefault();
        save(anchor);
      }
    },
    true,
  );

  if (window !== window.top) return;

  window.suzuriSetColors = (colors) => {
    for (const [name, value] of Object.entries(colors)) {
      document.documentElement.style.setProperty(`--suzuri-${name}`, value);
    }
  };

  // The output is as tall as its page. A page sized relative to its window, such as
  // one using `100vh`, would answer each resize with another height, so after a few
  // of those the first height is kept.
  let reported = 0;
  let settled = 0;
  let mismatches = 0;
  let width = window.innerWidth;
  const contentHeight = () => {
    const root = document.documentElement;
    const body = getComputedStyle(document.body);
    const scrollbar = window.innerHeight - root.clientHeight;
    const margins = parseFloat(body.marginTop) + parseFloat(body.marginBottom);
    const height = Math.max(
      root.getBoundingClientRect().height,
      document.body.scrollHeight + margins,
    );
    return Math.ceil(height + scrollbar);
  };
  const send = (height) => {
    if (height === reported) return;
    reported = height;
    post({ type: "height", height });
  };
  const report = () => {
    if (mismatches < 3 && document.body) send(contentHeight());
  };
  window.addEventListener("resize", () => {
    if (window.innerWidth !== width) {
      width = window.innerWidth;
      mismatches = 0;
      report();
      return;
    }
    const answersReport = Math.abs(window.innerHeight - reported) <= 1;
    if (!answersReport || mismatches >= 3) return;
    if (Math.abs(contentHeight() - reported) <= 1) {
      mismatches = 0;
      return;
    }
    if (mismatches === 0) settled = reported;
    mismatches += 1;
    if (mismatches >= 3) send(settled);
    else report();
  });
  document.addEventListener("DOMContentLoaded", () => {
    const observer = new ResizeObserver(report);
    observer.observe(document.documentElement);
    observer.observe(document.body);
    new MutationObserver(report).observe(document.body, {
      childList: true,
      subtree: true,
    });
    report();
  });
  window.addEventListener("load", report);
})();
