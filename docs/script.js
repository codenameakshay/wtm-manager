// Page behaviour that doesn't need 3D. The scene is loaded from here so a failure falls back to the plain layout.
const REPO = "https://github.com/codenameakshay/wtm-manager";
const LATEST = REPO + "/releases/latest/download/";
const $ = (selector) => document.querySelector(selector);
const announce = (message) => { const el = $("#status"); if (el) el.textContent = message; };

import("./scene.js?v=3").catch((error) => {
  console.warn("wtm: showing the page without 3D.", error);
  document.documentElement.classList.remove("ready");
  document.documentElement.classList.add("no-webgl");
});

// Offer the visitor's own platform first. Anything unknown keeps the neutral "See the downloads".
const agent = navigator.userAgent;
const windows = /windows/i.test(agent);
const handheld = /android|iphone|ipad|mobile/i.test(agent) || (/mac/i.test(agent) && navigator.maxTouchPoints > 1);
const linux = !handheld && /linux/i.test(agent);
const mac = !handheld && /macintosh/i.test(agent);
const main = $("[data-download-primary]");
function primary(href, label, note) {
  main.href = href;
  main.textContent = label;
  $("#hero-note").textContent = note;
  $("#all-downloads").hidden = false;
}
const linuxApp = (arm) => primary(LATEST + `WTM-linux-${arm ? "aarch64" : "x86_64"}.deb`, "Download for Linux", `${arm ? "ARM64" : "x86_64"} .deb. Free and open source.`);
if (handheld) {
  main.hidden = $("#hero-note").hidden = true;
  $('[data-copy="#site-link"]').hidden = $("#phone-note").hidden = $("#all-downloads").hidden = false;
} else if (windows) primary("#windows", "See Windows options", "Free and open source.");
else if (linux) linuxApp(/aarch64|arm64/i.test(agent));
else if (mac) {
  primary(LATEST + "WTM-macOS.zip", "Download for macOS", "Apple Silicon. Free and open source.");
  $("#intel-note").hidden = false;
}
// Chrome and Edge also know the processor. Safari and Firefox don't say, so the notes on the page cover them.
if (mac || linux) navigator.userAgentData?.getHighEntropyValues(["architecture"]).then(({ architecture }) => {
  if (linux && architecture === "arm") linuxApp(true);
  if (mac && architecture === "x86") {
    primary("#cli", "Get the terminal version", "For Intel Macs. The app needs Apple Silicon. Free and open source.");
    $("#intel-note").hidden = true;
  }
}).catch(() => {});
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

    const zip = assets.find((a) => /^wtm-(gui|windows).*\.zip$/i.test(a.name));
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
    } else {
      const source = document.createElement("a");
      source.href = "#source";
      source.textContent = "build the command line from source";
      file.replaceChildren(`Not in ${tag}. Until a release has it, `, source, ".");
      get.hidden = true;
      if (windows && !handheld) $("#hero-note").textContent = `There’s no Windows download in ${tag} yet. You can build the command line from source.`;
    }
    // ponytail: v0.11.1 breaks zsh by naming a variable "status". The page's line works around it; drop the workaround once v0.11.1 is old news.
    if (tag !== "v0.11.1") $("#zsh-line").textContent = String.raw`printf '\neval "$(command wtm init zsh)"\n' >> ~/.zshrc`;
    $("#powershell").hidden = !assets.some((a) => a.name === "wtm-installer.ps1");
  })
  .catch(() => {});

// Recordings play only while they can be seen, and only by hand when the visitor prefers less motion.
const video = $("#demo");
const still = matchMedia("(prefers-reduced-motion: reduce)");
let seen = false, current = "tui", stopped = false; // stopped: the visitor paused it, so scrolling back must not restart it
const play = () => { if (seen && !stopped && !still.matches) video.play().catch(() => {}); };
video.addEventListener("play", () => { stopped = false; });
video.addEventListener("pause", () => { if (seen && !document.hidden) stopped = true; });
new IntersectionObserver(([entry]) => {
  seen = entry.isIntersecting;
  if (seen) play(); else video.pause();
}, { threshold: 0.4 }).observe(video);
for (const button of document.querySelectorAll("[data-demo]")) {
  button.addEventListener("click", () => {
    const name = button.dataset.demo;
    stopped = false;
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
    const code = button.dataset.copy ? $(button.dataset.copy) : button.previousElementSibling, label = button.dataset.label ??= button.textContent;
    clearTimeout(timer);
    try {
      await navigator.clipboard.writeText(code.textContent);
      button.textContent = "Copied";
      announce("Copied to clipboard.");
    } catch {
      getSelection()?.selectAllChildren(code);
      button.textContent = handheld ? "Selected" : /mac/i.test(agent) ? "Press ⌘C" : "Press Ctrl C";
      announce(button.dataset.copy ? "Link selected." : "Command selected.");
    }
    timer = setTimeout(() => (button.textContent = label), 1600);
  });
}
