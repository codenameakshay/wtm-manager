// Page behaviour that doesn't need 3D. The scene is loaded from here so a failure falls back to the plain layout.
const REPO = "https://github.com/codenameakshay/wtm-manager";
const LATEST = REPO + "/releases/latest/download/";
const $ = (selector) => document.querySelector(selector);
const announce = (message) => { const el = $("#status"); if (el) el.textContent = message; };

import("./scene.js?v=2").catch((error) => {
  console.warn("wtm: showing the page without 3D.", error);
  document.documentElement.classList.remove("ready");
  document.documentElement.classList.add("no-webgl");
});

// Offer the visitor's own platform first. Browsers can't tell ARM Linux apart, so that build stays in the list below.
const agent = navigator.userAgent;
const windows = /windows/i.test(agent);
const handheld = /android|iphone|ipad|mobile/i.test(agent) || (/mac/i.test(agent) && navigator.maxTouchPoints > 1);
const linux = !handheld && /linux/i.test(agent);
function primary(href, label, note) {
  const link = $("[data-download-primary]");
  link.href = href;
  link.textContent = label;
  $("#hero-note").textContent = note;
}
if (handheld) primary("#download", "See the downloads", "For macOS and Linux. Free and open source.");
else if (windows) primary("#download", "See the downloads", "Free and open source.");
else if (linux) primary(LATEST + "WTM-linux-x86_64.deb", "Download for Linux", "x86_64 .deb. Free and open source.");
if (windows) $("#palette-key").textContent = "Ctrl K";
else if (linux) $("#palette-key").textContent = "Super K";

// Every link works without this request, except on Windows: those files are only offered once a release has them.
fetch("https://api.github.com/repos/codenameakshay/wtm-manager/releases/latest")
  .then((response) => (response.ok ? response.json() : Promise.reject()))
  .then(({ tag_name: tag, published_at: published, assets }) => {
    if (!tag || !Array.isArray(assets)) return;
    const parsed = published ? new Date(published) : null;
    const date = parsed && !Number.isNaN(parsed.getTime()) ? parsed.toLocaleDateString("en", { year: "numeric", month: "long", day: "numeric" }) : "";
    $("#release").textContent = `Latest is ${tag}${date ? ` from ${date}` : ""}. `;
    const size = (asset) => (Number.isFinite(asset.size) ? (asset.size / 1048576).toFixed(1) + " MB" : "");
    for (const slot of document.querySelectorAll("[data-size]")) {
      const asset = assets.find((a) => a.name === slot.dataset.size);
      if (asset) slot.textContent = size(asset);
    }

    const zip = assets.find((a) => /^wtm-gui-.*windows\.zip$/.test(a.name));
    const file = $("#windows .file"), get = $("#windows .button");
    if (zip) {
      const name = document.createElement("code");
      name.textContent = zip.name;
      const bytes = size(zip);
      file.replaceChildren(name, bytes ? " " + bytes : "");
      get.href = zip.browser_download_url;
      get.textContent = "Download";
      get.setAttribute("aria-label", "Download for Windows, x86_64");
      $("#windows-note").hidden = false;
      if (windows && !handheld) primary(zip.browser_download_url, "Download for Windows", "x86_64. Free and open source.");
      else if (handheld) $("#hero-note").textContent = "For macOS, Linux and Windows. Free and open source.";
    } else {
      file.textContent = `Not in ${tag}. It’s coming in a later release.`;
      get.hidden = true;
    }
    $("#powershell").hidden = !assets.some((a) => a.name === "wtm-installer.ps1");
  })
  .catch(() => {});

// Recordings play only while they can be seen, and only by hand when the visitor prefers less motion.
const video = $("#demo");
const still = matchMedia("(prefers-reduced-motion: reduce)");
let seen = false, current = "tui";
const play = () => { if (seen && !still.matches) video.play().catch(() => {}); };
new IntersectionObserver(([entry]) => {
  seen = entry.isIntersecting;
  if (seen) play(); else video.pause();
}, { threshold: 0.4 }).observe(video);
for (const button of document.querySelectorAll("[data-demo]")) {
  button.addEventListener("click", () => {
    const name = button.dataset.demo;
    if (name === current) { play(); return; }
    current = name;
    for (const other of document.querySelectorAll("[data-demo]")) other.setAttribute("aria-pressed", String(other === button));
    video.poster = `media/${name}.webp`;
    video.src = `media/${name}.mp4`;
    video.setAttribute("aria-label", `Recording of wtm ${name}`);
    announce(`Showing wtm ${name} recording.`);
    play();
  });
}

for (const button of document.querySelectorAll("[data-copy]")) {
  let timer;
  button.addEventListener("click", async () => {
    const code = button.previousElementSibling;
    clearTimeout(timer);
    try {
      await navigator.clipboard.writeText(code.textContent);
      button.textContent = "Copied";
      announce("Copied to clipboard.");
    } catch {
      getSelection()?.selectAllChildren(code);
      button.textContent = handheld ? "Selected" : /mac/i.test(agent) ? "Press ⌘C" : "Press Ctrl C";
      announce("Command selected.");
    }
    timer = setTimeout(() => (button.textContent = "Copy"), 1600);
  });
}
