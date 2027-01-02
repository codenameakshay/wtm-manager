// The folder scene: 44 folders float, stack up, then land in the app's list as the page scrolls.
// three.js 0.180.0 is in vendor/three (MIT, see LICENSE there).
import * as THREE from "three";
import { RoomEnvironment } from "./vendor/three/RoomEnvironment.js";

const { clamp, lerp } = THREE.MathUtils;
const reduced = matchMedia("(prefers-reduced-motion: reduce)").matches;
const narrowQuery = matchMedia("(max-width: 760px), (max-aspect-ratio: 9/10)");
/** 0 while x is below a, 1 above b, eased between. */
const ramp = (x, a, b) => { const t = clamp((x - a) / (b - a), 0, 1); return t * t * (3 - 2 * t); };
/** Frame-rate independent approach. Jumps straight there when snapping or preferring less motion. */
const damp = (from, to, rate, dt, snap) => (snap ? to : THREE.MathUtils.damp(from, to, rate, dt));
/** How far a tall section has scrolled past, 0 to 1. */
const through = (el) => { const r = el.getBoundingClientRect(); return clamp(-r.top / Math.max(1, r.height - innerHeight), 0, 1); };
/** Seeded random, so the folders are in the same places on every visit. */
let seed = 21;
const random = () => { seed = (seed + 0x6d2b79f5) | 0; let t = Math.imul(seed ^ (seed >>> 15), 1 | seed); t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t; return ((t ^ (t >>> 14)) >>> 0) / 4294967296; };

/* Renderer, camera and light */

const canvas = document.querySelector(".stage");
const renderer = new THREE.WebGLRenderer({ canvas, antialias: true, alpha: true, powerPreference: "high-performance" });
renderer.toneMapping = THREE.NeutralToneMapping;
renderer.shadowMap.enabled = true;
renderer.shadowMap.type = THREE.PCFSoftShadowMap;
let pixelRatio = Math.min(devicePixelRatio, 2);
renderer.setPixelRatio(pixelRatio);

const scene = new THREE.Scene();
const camera = new THREE.PerspectiveCamera(30, 1, 0.1, 100);
function buildEnvironment() {
  scene.environment?.dispose();
  const pmrem = new THREE.PMREMGenerator(renderer);
  const room = new RoomEnvironment();
  scene.environment = pmrem.fromScene(room, 0.04).texture;
  scene.environmentIntensity = 0.8;
  room.dispose();
  pmrem.dispose();
}
buildEnvironment();

const light = new THREE.DirectionalLight(0xffffff, 2.3);
light.position.set(-5, 8, 10);
light.castShadow = true;
light.shadow.mapSize.set(2048, 2048);
Object.assign(light.shadow.camera, { left: -9, right: 9, top: 9, bottom: -9, near: 0.1, far: 40 });
light.shadow.radius = 6;
light.shadow.bias = -0.0004;
light.shadow.normalBias = 0.03;
scene.add(light);

/* The app window: four real captures, stacked and cross-faded */

const UNIT = 400; // capture pixels per scene unit
const WIDTH = 2360, HEIGHT = 1520, CORNER = 32; // of a capture, in its own pixels
/* Where things are in the captures. Retake one, and these have to follow. */
const ROW = { x: 472, y: 290, pitch: 104, last: 10 }; // app.webp: the mark of the first worktree, and the last row that fits
const NEW_BUTTON = { x: 2140, y: 48 }; // app.webp
const DIALOG_ROW = { x: 1180, y: 690, pitch: 82 }; // app-hosts-cleanup.webp: the first worktree to go
const textures = new THREE.TextureLoader();
let ready = false;
const load = (file) => { const t = textures.load(new URL(`media/${file}?v=2`, import.meta.url).href, () => { renderer.initTexture(t); if (reduced && ready) redraw(); }); t.colorSpace = THREE.SRGBColorSpace; t.anisotropy = renderer.capabilities.getMaxAnisotropy(); return t; };

function roundedRect(w, h, r) {
  const x = w / 2, y = h / 2, shape = new THREE.Shape();
  shape.absarc(x - r, y - r, r, 0, Math.PI / 2);
  shape.absarc(r - x, y - r, r, Math.PI / 2, Math.PI);
  shape.absarc(r - x, r - y, r, Math.PI, Math.PI * 1.5);
  shape.absarc(x - r, r - y, r, Math.PI * 1.5, Math.PI * 2);
  return shape;
}

const appWindow = new THREE.Group();
scene.add(appWindow);
const W = WIDTH / UNIT, H = HEIGHT / UNIT;
const face = new THREE.ShapeGeometry(roundedRect(W, H, CORNER / UNIT), 12);
for (let i = 0; i < face.attributes.uv.count; i++) {
  face.attributes.uv.setXY(i, face.attributes.position.getX(i) / W + 0.5, face.attributes.position.getY(i) / H + 0.5);
}
const captures = ["app.webp", "app-palette.webp", "app-hosts.webp", "app-hosts-cleanup.webp"].map((file, i) => {
  const front = new THREE.Mesh(face, new THREE.MeshBasicMaterial({ map: load(file), toneMapped: false, transparent: true }));
  appWindow.add(front);
  return { front, shown: i ? 0 : 1 };
});
const frame = new THREE.Mesh(
  new THREE.ExtrudeGeometry(roundedRect(W, H, CORNER / UNIT), { depth: 0.1, bevelEnabled: false, curveSegments: 12 }),
  new THREE.MeshStandardMaterial({ color: 0xd8d8de, roughness: 0.45, metalness: 0.4 }));
frame.position.z = -0.105;
frame.castShadow = true;
const shade = new THREE.Mesh(face, new THREE.ShadowMaterial({ color: 0x22104d, opacity: 0.2 })); // folders cast shadows on the screen
shade.position.z = 0.03;
shade.renderOrder = 3;
shade.receiveShadow = true;
appWindow.add(frame, shade);
/** A point on the capture, in its own pixels, as a place in the scene. */
const onScreen = (out, x, y) => appWindow.localToWorld(out.set((x - WIDTH / 2) / UNIT, (HEIGHT / 2 - y) / UNIT, 0.05));

/* Folders: a back board with a tab, a sheet of paper, and a front flap on a hinge */

function board(w, h, tab) {
  const r = 0.06, x = w / 2, y = h / 2, s = new THREE.Shape();
  s.moveTo(r - x, -y); s.lineTo(x - r, -y); s.quadraticCurveTo(x, -y, x, r - y);
  s.lineTo(x, y - r); s.quadraticCurveTo(x, y, x - r, y);
  if (tab) {
    s.lineTo(0.56 - x, y); s.quadraticCurveTo(0.5 - x, y, 0.47 - x, y + 0.07); s.quadraticCurveTo(0.44 - x, y + 0.13, 0.38 - x, y + 0.13);
    s.lineTo(r - x, y + 0.13); s.quadraticCurveTo(-x, y + 0.13, -x, y + 0.07);
  } else { s.lineTo(r - x, y); s.quadraticCurveTo(-x, y, -x, y - r); }
  s.lineTo(-x, r - y); s.quadraticCurveTo(-x, -y, r - x, -y);
  return new THREE.ExtrudeGeometry(s, { depth: 0.02, bevelEnabled: true, bevelSize: 0.008, bevelThickness: 0.008, bevelSegments: 2 });
}
const backBoard = board(1.3, 0.92, true);
const flapBoard = board(1.3, 0.8, false).translate(0, 0.4, 0);
const paper = new THREE.BoxGeometry(1.16, 0.82, 0.012);
const labelPlane = new THREE.PlaneGeometry(1.1, 0.206);
const manila = ["#ffcf62", "#ffc247", "#ffd983"].map((color) => new THREE.MeshStandardMaterial({ color, roughness: 0.75 }));
const inside = new THREE.MeshStandardMaterial({ color: "#e8a22d", roughness: 0.8 });
const white = new THREE.MeshStandardMaterial({ color: "#fffaf0", roughness: 0.9 });

function drawing(width, height, paint) {
  const c = document.createElement("canvas"); c.width = width; c.height = height;
  paint(c.getContext("2d"));
  const map = new THREE.CanvasTexture(c); map.colorSpace = THREE.SRGBColorSpace; map.anisotropy = 8;
  return map;
}
await document.fonts?.load('500 40px "Special Gothic"').catch(() => {});

const NEW = "feature/search", FINISHED = ["feature/login", "agent-7f3a", "fix/cache-headers"]; // the three in the Clean Up capture
// The same 44, in the same order, as the list in media/app.webp.
const names = ["main", "agent-7f3a", "agent/eval", "bump-sdk", "chore/deps", "cursor/40aba", "demo", "discovery-brief", "docs/readme", "drawer-fix", "feature/login", "feature/pay", "feature/search", "fix/cache-headers", "fix/crash", "fix/flaky", "fix/paths", "fix/typo", "hotfix", "old-demo", "old/experiment", "perf/list",
  "redesign-plan", "redesign-prompt", "release/1.2", "revert-12", "review-467", "review-design", "spike/router", "task-20d8", "task-5ae1", "task-91c2", "task-c04d", "task-e77b", "temp", "test/ci", "try-again", "try-again-2", "ui/dark", "website", "wip", "wip-2", "wip-6e73f", "wip-agent"];

const folders = names.map((name, i) => {
  const group = new THREE.Group(), hinge = new THREE.Group();
  const back = new THREE.Mesh(backBoard, inside), sheet = new THREE.Mesh(paper, white), flap = new THREE.Mesh(flapBoard, manila[i % 3]);
  for (const part of [back, sheet, flap]) part.castShadow = part.receiveShadow = true;
  const label = new THREE.Mesh(labelPlane, new THREE.MeshBasicMaterial({ transparent: true, toneMapped: false, map: drawing(512, 96, (x) => {
    x.fillStyle = "#3d2408"; x.font = '500 58px "Special Gothic", sans-serif'; x.textBaseline = "middle"; x.fillText(name, 6, 50, 500);
  }) }));
  sheet.position.set(0, 0.03, 0.035);
  hinge.position.set(0, -0.46, 0.055);
  label.position.set(-0.03, 0.62, 0.032);
  hinge.add(flap, label);
  group.add(back, sheet, hinge);
  scene.add(group);
  const angle = i * 2.39996, ring = 3.7 + Math.sqrt(i / 44) * 4.7; // golden-angle ring
  const storm = new THREE.Vector3(Math.cos(angle) * ring * 1.05, Math.sin(angle) * ring * 0.6, -1.5 - random() * 5 + (i % 5 === 0 ? 2.5 : 0));
  const reach = (12.5 - storm.z) / 12.5; // how much wider the view is at this depth
  if (Math.abs(storm.y) < 2.1 * reach) storm.x = Math.sign(storm.x) * Math.max(Math.abs(storm.x), 4.75 * reach); // keep the headline clear
  return {
    group, hinge, sheet, name, open: 0.14 + random() * 0.16, delay: (i / 44) * 0.12,
    spin: [random() * 6, random() * 6, random() * 6], rate: 0.3 + random() * 0.5, storm,
    pile: new THREE.Vector3(2.3 + (((i * 7) % 4) - 1.5) * 0.34 + (random() - 0.5) * 0.5, -2.35 + i * 0.118, 0.6 + (random() - 0.5) * 0.5),
    turn: (random() - 0.5) * 0.9,
  };
});

const fresh = folders.find((f) => f.name === NEW);
const env = new THREE.Mesh(new THREE.PlaneGeometry(1.16, 0.82), new THREE.MeshBasicMaterial({ transparent: true, map: drawing(696, 492, (x) => {
  x.fillStyle = "#22104d"; x.font = "600 84px ui-monospace, Menlo, Consolas, monospace"; x.fillText(".env", 44, 106);
  x.fillStyle = "#22104d38"; [430, 540, 360, 480].forEach((w, i) => x.fillRect(46, 160 + i * 52, w, 18));
}) }));
env.position.z = 0.0075;
fresh.sheet.add(env);
const finished = FINISHED.map((name) => folders.find((f) => f.name === name));

/* One frame */

const byId = (id) => document.getElementById(id);
const story = byId("top"), sections = ["new", "find", "hosts", "clean"].map(byId);
const beats = [...document.querySelectorAll(".beat")];
const CAPTURE = [0, 0, 1, 2, 3]; // which capture each section shows, starting with the story
const pointer = new THREE.Vector2();
const at = new THREE.Vector3(), to = new THREE.Vector3(), to2 = new THREE.Vector3(), euler = new THREE.Euler(), qa = new THREE.Quaternion(), qb = new THREE.Quaternion();
let narrow = false, distance = 12.5, progress = null, yaw = -0.2, sideX = 1.5, making = 0, clearing = 0;

function update(dt, time) {
  let raw = through(story);
  if (reduced) raw = raw < 0.2 ? 0 : raw < 0.62 ? 0.47 : 1; // three still pictures instead of a flight
  let current = 0;
  sections.forEach((el, i) => { if (el.getBoundingClientRect().top < innerHeight * 0.445) current = i + 1; });
  const t = through(sections[0]);
  const targetMaking = reduced ? (current === 1 ? 1 : 0) : ramp(t, 0.08, 0.5) - ramp(t, 0.86, 1);
  const targetClearing = reduced ? 0 : through(sections[3]);
  const snap = reduced || progress === null || Math.abs(raw - progress) > 0.45 || Math.abs(targetClearing - clearing) > 0.45;
  progress = damp(progress ?? raw, raw, 7, dt, snap);
  const leaving = narrow && story.getBoundingClientRect().bottom < innerHeight * 0.9; // on phones the text would cross the window
  const beat = leaving ? -1 : progress < 0.13 ? 0 : progress > 0.31 && progress < 0.55 ? 1 : progress > 0.68 ? 2 : -1;
  beats.forEach((el, i) => el.classList.toggle("on", i === beat));
  if (beat !== 0 && beats[0].contains(document.activeElement)) document.activeElement.blur();

  camera.position.set(pointer.x * 0.5, 0.1 + pointer.y * 0.3, distance);
  camera.lookAt(0, 0, 0);

  // The window: which capture it shows, which side it stands on, and its rise from below.
  captures.forEach((c, i) => {
    const on = i === CAPTURE[current];
    c.shown = damp(c.shown, on ? 1 : 0, 7, dt, snap);
    c.front.visible = c.shown > 0.01;
    c.front.material.opacity = c.shown;
    c.front.position.z = on ? 0.02 : i * 0.001;
    c.front.renderOrder = on ? 2 : 1;
  });
  const side = current % 2 ? -1 : 1, arrive = ramp(progress, 0.52, 0.78);
  yaw = damp(yaw, side * -0.2, 3, dt, snap);
  sideX = damp(sideX, side * 1.5, 3, dt, snap);
  appWindow.visible = arrive > 0.001;
  appWindow.position.set(narrow ? 0 : sideX, (narrow ? 2.1 : 0) - (1 - arrive) * 10, 0);
  appWindow.rotation.set(-0.03, narrow ? yaw * 0.4 : yaw, 0);
  appWindow.scale.setScalar(narrow ? 0.86 : 1.14);
  appWindow.updateMatrixWorld();

  folders.forEach((f, i) => {
    const pile = ramp(progress, 0.16 + f.delay, 0.3 + f.delay), home = ramp(progress, 0.56 + f.delay, 0.74 + f.delay), sway = time * 0.06 + i;
    at.copy(f.storm);
    at.x += Math.sin(sway * 2 + f.spin[0]) * 0.3;
    at.y += Math.cos(sway * 1.7 + f.spin[1]) * 0.3;
    if (narrow) { at.x *= 0.5; at.y = at.y * 0.52 + 3.3; }
    at.lerp(to.copy(f.pile).add(narrow ? to2.set(-2.3, 1.2, 0) : to2.set(0, 0, 0)), pile);
    at.y += Math.sin(pile * Math.PI) * 1.1;
    // Each folder lands on its own mark in the list. The rest go to the last row, where the list scrolls on.
    at.lerp(onScreen(to, ROW.x, ROW.y + Math.min(i, ROW.last) * ROW.pitch), home);
    at.z += Math.sin(home * Math.PI) * 1.4;
    f.group.position.copy(at);
    qa.setFromEuler(euler.set(Math.sin(time * f.rate + f.spin[0]) * 0.5, Math.sin(time * f.rate * 0.8 + f.spin[1]) * 0.6, Math.sin(time * f.rate * 0.6 + f.spin[2]) * 0.4, "XYZ"));
    qa.slerp(qb.setFromEuler(euler.set(-1.32, f.turn, 0, "YXZ")), pile);
    f.group.quaternion.copy(qa).slerp(appWindow.quaternion, home);
    f.group.scale.setScalar(lerp(1, 0.04, home));
    f.hinge.rotation.x = lerp(f.open, 0.03, pile);
    f.group.visible = home < 0.985;
  });

  // "New ones start ready": one folder comes out of the New Worktree button and opens.
  fresh.sheet.position.y = 0.03;
  making = damp(making, targetMaking, 7, dt, snap);
  if (making > 0.002) {
    const { group, hinge } = fresh, open = ramp(making, 0.55, 1);
    group.visible = true;
    group.position.copy(onScreen(to, NEW_BUTTON.x, NEW_BUTTON.y)).lerp(narrow ? to2.set(0.7, 0.7, 1.4) : to2.set(sideX + 1.75, -0.95 + Math.sin(time * 0.9) * 0.05, 1.7), making);
    group.position.z += Math.sin(making * Math.PI) * 0.6;
    group.quaternion.copy(appWindow.quaternion).slerp(qb.setFromEuler(euler.set(-0.12, -0.3, 0.07, "XYZ")), making);
    group.scale.setScalar(lerp(0.04, narrow ? 1.35 : 1.6, making));
    hinge.rotation.x = 0.03 + open * 0.62;
    fresh.sheet.position.y = 0.03 + open * 0.34;
  }

  // "Then clear out the finished ones": the three in the dialog leave the window and drop away.
  clearing = damp(clearing, progress < 0.85 ? 0 : targetClearing, 9, dt, snap || progress < 0.85);
  finished.forEach((f, i) => {
    const start = 0.3 + i * 0.13, out = ramp(clearing, start, start + 0.2), fall = clamp((clearing - start - 0.16) / 0.28, 0, 1) ** 2;
    if (out < 0.002) return;
    f.group.visible = fall < 1;
    onScreen(at, DIALOG_ROW.x, DIALOG_ROW.y + i * DIALOG_ROW.pitch).lerp(narrow ? to2.set((i - 1) * 1.3, 1.7, 1.6) : to2.set(sideX + (i - 1) * 1.55, 0.35 - i * 0.2, 2), out);
    at.y -= fall * 9;
    f.group.position.copy(at);
    f.group.quaternion.copy(appWindow.quaternion).multiply(qb.setFromEuler(euler.set(fall * 2.4, (i - 1) * 0.35 * out, ((i % 2 ? 1 : -1) * (0.12 + fall * 1.5)) * out, "XYZ")));
    f.group.scale.setScalar(lerp(0.06, narrow ? 0.85 : 1.05, out));
    f.hinge.rotation.x = 0.03 + out * 0.2;
  });
}

/* Loop: runs only while the scene can be seen. With reduced motion it redraws on scroll instead. */

let raf = 0, last = 0, time = 0, inView = true, lost = false, slow = 0, frames = 0;
function fallback(error) {
  if (error) console.warn("wtm: showing the page without 3D.", error);
  lost = true;
  wake();
  document.documentElement.classList.remove("ready");
  document.documentElement.classList.add("no-webgl");
}
function draw(dt) {
  if (lost) return;
  try { update(dt, time); renderer.render(scene, camera); }
  catch (error) { fallback(error); }
}
function tick(now) {
  raf = requestAnimationFrame(tick);
  const seconds = (now - last) / 1000, dt = Math.min(seconds, 0.05);
  last = now; time += dt;
  draw(dt);
  // Drop resolution in steps if this machine can't hold a steady rate.
  if (++frames > 60 && pixelRatio > 1 && seconds < 0.3) {
    slow = slow * 0.95 + seconds * 0.05;
    if (slow > 0.026) { pixelRatio = Math.max(1, pixelRatio - 0.5); renderer.setPixelRatio(pixelRatio); slow = frames = 0; }
  }
}
function wake() {
  const run = inView && !document.hidden && !reduced && !lost;
  if (run && !raf) { last = performance.now(); raf = requestAnimationFrame(tick); }
  if (!run && raf) { cancelAnimationFrame(raf); raf = 0; }
  if (reduced && inView && !document.hidden && !lost) redraw();
}
let queued = false;
function redraw() {
  if (!inView || document.hidden || lost || queued) return;
  queued = true;
  requestAnimationFrame(() => { queued = false; draw(1); });
}
function resize() {
  const width = canvas.clientWidth, height = canvas.clientHeight;
  if (!width || !height) return;
  narrow = narrowQuery.matches;
  distance = narrow ? 23 : 12.5 * Math.max(1, 1.6 / (width / height)); // framed for 16:10, so stand further back in squarer windows
  renderer.setSize(width, height, false);
  camera.aspect = width / height;
  camera.updateProjectionMatrix();
  draw(0);
}

canvas.addEventListener("webglcontextlost", (e) => { e.preventDefault(); fallback(); });
canvas.addEventListener("webglcontextrestored", () => {
  lost = false;
  buildEnvironment();
  document.documentElement.classList.remove("no-webgl");
  document.documentElement.classList.add("ready");
  resize();
  wake();
});

renderer.compile(scene, camera); // with the textures above, prepared now so nothing stalls mid-scroll
resize();
ready = true;
if (!lost) document.documentElement.classList.add("ready");
new ResizeObserver(resize).observe(canvas);
new IntersectionObserver(([entry]) => { inView = entry.isIntersecting; wake(); }).observe(byId("scene"));
document.addEventListener("visibilitychange", wake);
if (!reduced) addEventListener("pointermove", (e) => { if (e.pointerType !== "touch") pointer.set((e.clientX / innerWidth) * 2 - 1, 1 - (e.clientY / innerHeight) * 2); }, { passive: true });
if (reduced) addEventListener("scroll", redraw, { passive: true });
wake();
