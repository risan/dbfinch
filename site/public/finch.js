// The goldfinch. Small finches fly in bounds: a burst of wingbeats carries them
// up, then they tuck their wings and glide for a beat. Every pose is hand-drawn
// vector art with articulated head, tail, wing, body and eyelid layers.
const POSES = {
  perch: `
    <g class="legs">
      <path class="leg" d="M1 -10 L3 0 M-3 0 H8 M9 -11 L12 0 M7 0 H17"/>
      <path class="claw" d="M-2 0 C-3 2 -1 3 1 2 M16 0 C17 2 16 3 14 2"/>
    </g>
    <g class="tail">
      <path class="plume" d="M-20 -23 L-47 9 L-40 11 L-37 6 L-33 12 L-14 -20 Z"/>
      <path class="tail-edge" d="M-24 -16 L-42 7"/>
    </g>
    <g class="body-group">
      <path class="gold" d="M22 -50 C31 -38 27 -20 14 -12 C3 -6 -11 -7 -23 -15 C-26 -17 -28 -19 -28 -22 C-22 -33 -16 -45 -10 -54 C-5 -62 -1 -67 5 -70 Z"/>
      <path class="belly" d="M19 -43 C24 -34 21 -21 11 -15 C4 -11 -6 -11 -14 -15 C-4 -18 9 -28 19 -43 Z"/>
      <g class="wing">
        <path class="plume" d="M4 -49 C-6 -48 -14 -37 -20 -27 C-25 -18 -32 -8 -39 0 C-25 -4 -12 -10 -2 -20 C6 -30 10 -42 4 -49 Z"/>
        <path class="bar" d="M-9 -36 C-4 -33 0 -30 2 -25 M-17 -24 C-12 -22 -9 -20 -7 -16"/>
      </g>
      <g class="head">
        <path class="beak-low" d="M25 -59 L37 -56.5 L25 -53 Z"/>
        <path class="beak" d="M25 -65 L39 -57.5 L25 -57.5 Z"/>
        <path class="gold" d="M27 -59 C27 -51 21 -44.5 13.5 -44.5 C6 -44.5 0 -51 0 -59 C0 -67 6 -73 13.5 -73 C21 -73 27 -67 27 -59 Z"/>
        <path class="plume" d="M27 -62 C25 -71 19 -74 13 -73 C8 -73 5 -71 3 -68 C10 -67 18 -65 27 -62 Z"/>
        <circle class="eye" cx="18.5" cy="-60" r="2.2"/>
        <circle class="catchlight" cx="19.2" cy="-60.8" r="0.75"/>
        <path class="eyelid" d="M15.8 -62.4 H21.2 V-57.6 H15.8 Z"/>
      </g>
    </g>
  `,
  up: `
    <path class="plume far" d="M14 -10 C19 -28 14 -48 4 -60 C-6 -48 -10 -30 -5 -10 Z"/>
    <path class="plume" d="M-26 -3 L-55 -8 L-49 -2 L-55 4 L-26 1 Z"/>
    <path class="gold" d="M33 -4 C32 -12 24 -17 15 -15 C-1 -14 -17 -9 -30 -4 C-32 -2 -32 0 -30 1 C-15 8 2 12 16 9 C27 7 33 2 33 -4 Z"/>
    <path class="belly" d="M25 2 C15 7 -1 8 -14 4 C-3 5 11 4 25 2 Z"/>
    <path class="beak" d="M31 -9 L45 -3 L32 1 Z"/>
    <path class="plume" d="M33 -6 C31 -14 24 -17 16 -15 C21 -12 27 -9 33 -6 Z"/>
    <circle class="eye" cx="25" cy="-5" r="2.1"/>
    <circle class="catchlight" cx="25.6" cy="-5.7" r="0.7"/>
    <path class="plume" d="M10 -6 C10 -25 -2 -49 -19 -62 C-26 -45 -23 -22 -12 -5 Z"/>
    <path class="bar" d="M-11 -33 C-6 -31 -1 -31 4 -34 M-10 -20 C-5 -18 1 -19 6 -22"/>
  `,
  high: `
    <path class="plume far" d="M13 -10 C12 -25 2 -39 -12 -46 C-16 -34 -12 -20 -4 -10 Z"/>
    <path class="plume" d="M-26 -3 L-55 -8 L-49 -2 L-55 4 L-26 1 Z"/>
    <path class="gold" d="M33 -4 C32 -12 24 -17 15 -15 C-1 -14 -17 -9 -30 -4 C-32 -2 -32 0 -30 1 C-15 8 2 12 16 9 C27 7 33 2 33 -4 Z"/>
    <path class="belly" d="M25 2 C15 7 -1 8 -14 4 C-3 5 11 4 25 2 Z"/>
    <path class="beak" d="M31 -9 L45 -3 L32 1 Z"/>
    <path class="plume" d="M33 -6 C31 -14 24 -17 16 -15 C21 -12 27 -9 33 -6 Z"/>
    <circle class="eye" cx="25" cy="-5" r="2.1"/>
    <circle class="catchlight" cx="25.6" cy="-5.7" r="0.7"/>
    <path class="plume" d="M10 -6 C6 -23 -12 -40 -34 -46 C-34 -29 -24 -12 -11 -4 Z"/>
    <path class="bar" d="M-18 -30 C-14 -25 -9 -22 -3 -20 M-11 -21 C-7 -17 -2 -14 3 -12"/>
  `,
  mid: `
    <path class="plume far" d="M12 -10 C6 -22 -8 -32 -24 -35 C-24 -25 -18 -15 -8 -9 Z"/>
    <path class="plume" d="M-26 -3 L-55 -8 L-49 -2 L-55 4 L-26 1 Z"/>
    <path class="gold" d="M33 -4 C32 -12 24 -17 15 -15 C-1 -14 -17 -9 -30 -4 C-32 -2 -32 0 -30 1 C-15 8 2 12 16 9 C27 7 33 2 33 -4 Z"/>
    <path class="belly" d="M25 2 C15 7 -1 8 -14 4 C-3 5 11 4 25 2 Z"/>
    <path class="beak" d="M31 -9 L45 -3 L32 1 Z"/>
    <path class="plume" d="M33 -6 C31 -14 24 -17 16 -15 C21 -12 27 -9 33 -6 Z"/>
    <circle class="eye" cx="25" cy="-5" r="2.1"/>
    <circle class="catchlight" cx="25.6" cy="-5.7" r="0.7"/>
    <path class="plume" d="M10 -5 C2 -19 -22 -32 -45 -32 C-41 -18 -27 -6 -13 -2 Z"/>
    <path class="bar" d="M-21 -25 C-20 -19 -17 -14 -12 -9 M-10 -20 C-9 -15 -6 -11 -2 -8"/>
  `,
  down: `
    <path class="plume far" d="M15 0 C19 15 17 28 11 38 C2 30 -3 17 -3 3 Z"/>
    <path class="plume" d="M-26 -3 L-55 -8 L-49 -2 L-55 4 L-26 1 Z"/>
    <path class="gold" d="M33 -4 C32 -12 24 -17 15 -15 C-1 -14 -17 -9 -30 -4 C-32 -2 -32 0 -30 1 C-15 8 2 12 16 9 C27 7 33 2 33 -4 Z"/>
    <path class="belly" d="M25 2 C15 7 -1 8 -14 4 C-3 5 11 4 25 2 Z"/>
    <path class="beak" d="M31 -9 L45 -3 L32 1 Z"/>
    <path class="plume" d="M33 -6 C31 -14 24 -17 16 -15 C21 -12 27 -9 33 -6 Z"/>
    <circle class="eye" cx="25" cy="-5" r="2.1"/>
    <circle class="catchlight" cx="25.6" cy="-5.7" r="0.7"/>
    <path class="plume" d="M11 -4 C13 15 6 36 -6 49 C-17 37 -19 15 -12 -3 Z"/>
    <path class="bar" d="M-14 17 C-7 15 0 15 7 18 M-13 7 C-6 5 2 5 9 7"/>
  `,
  shut: `
    <path class="plume" d="M-26 -3 L-55 -8 L-49 -2 L-55 4 L-26 1 Z"/>
    <path class="gold" d="M33 -4 C32 -12 24 -17 15 -15 C-1 -14 -17 -9 -30 -4 C-32 -2 -32 0 -30 1 C-15 8 2 12 16 9 C27 7 33 2 33 -4 Z"/>
    <path class="belly" d="M25 2 C15 7 -1 8 -14 4 C-3 5 11 4 25 2 Z"/>
    <path class="beak" d="M31 -9 L45 -3 L32 1 Z"/>
    <path class="plume" d="M33 -6 C31 -14 24 -17 16 -15 C21 -12 27 -9 33 -6 Z"/>
    <circle class="eye" cx="25" cy="-5" r="2.1"/>
    <circle class="catchlight" cx="25.6" cy="-5.7" r="0.7"/>
    <path class="plume" d="M10 -7 C-6 -12 -26 -8 -44 -1 C-26 5 -4 6 10 -7 Z"/>
    <path class="bar" d="M-8 -8 C-7 -4 -8 -1 -10 2 M-17 -7 C-16 -4 -17 -1 -19 1"/>
  `,
  flare: `
    <path class="leg" d="M10 4 L18 19 M14 19 L23 18 M4 6 L10 20 M6 20 L15 20"/>
    <path class="plume far" d="M12 -14 C22 -28 24 -48 16 -59 C4 -47 -4 -30 -3 -12 Z"/>
    <path class="plume" d="M-21 4 L-47 22 L-38 22 L-36 16 L-30 25 L-11 9 Z"/>
    <path class="gold" d="M29 -12 C27 -21 19 -24 10 -20 C-5 -14 -17 -3 -26 7 C-27 10 -26 12 -24 12 C-8 14 9 11 21 4 C29 -1 31 -7 29 -12 Z"/>
    <path class="beak" d="M28 -18 L42 -14 L29 -8 Z"/>
    <path class="plume" d="M29 -14 C26 -22 19 -24 11 -20 C17 -18 23 -16 29 -14 Z"/>
    <circle class="eye" cx="21" cy="-12.5" r="2.1"/>
    <circle class="catchlight" cx="21.6" cy="-13.2" r="0.7"/>
    <path class="plume" d="M8 -11 C4 -30 -12 -49 -34 -56 C-34 -37 -24 -16 -9 -5 Z"/>
    <path class="bar" d="M-20 -36 C-15 -30 -9 -26 -2 -25 M-14 -24 C-9 -19 -3 -16 3 -15"/>
  `,
};

const BEAT = ["up", "high", "mid", "down", "mid", "high"];

const finch = (() => {
  const root = document.querySelector("#finch");
  const stage = root.parentElement;
  const still = matchMedia("(prefers-reduced-motion: reduce)").matches;
  const nap = (ms) => new Promise((done) => setTimeout(done, ms));

  root.innerHTML = `<svg viewBox="-64 -84 128 108" aria-hidden="true">${Object.entries(POSES)
    .map(([name, art]) => `<g class="pose" data-pose="${name}">${art}</g>`)
    .join("")}
    <g class="chirp">
      <path d="M40 -72 V-82 L47 -84 V-74" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"/>
      <circle cx="38" cy="-72" r="2.3" fill="currentColor"/>
      <circle cx="45" cy="-74" r="2.3" fill="currentColor"/>
    </g>
    <g class="puff">
      <circle cx="-12" cy="-2" r="2.5"/>
      <circle cx="14" cy="-3" r="2.2"/>
      <circle cx="0" cy="0" r="1.8"/>
    </g>
    <rect class="hit" x="-32" y="-78" width="72" height="82"/>
  </svg>`;

  const svg = root.firstElementChild;
  const bodyGroup = svg.querySelector(".body-group");
  const wing = svg.querySelector(".wing");
  const head = svg.querySelector(".head");
  const tail = svg.querySelector(".tail");
  const eyelid = svg.querySelector(".eyelid");
  const chirp = svg.querySelector(".chirp");
  const puff = svg.querySelector(".puff");
  const hit = svg.querySelector(".hit");
  const poses = [...svg.querySelectorAll(".pose")];

  let at = { x: 0, y: 0 };
  let facing = -1;
  let spot = 0.8;
  let flying = false;
  let hoveredRecently = false;
  let lastWatchAt = 0;
  let blinkTimer = 0;
  let glanceTimer = 0;
  let breathFrame = 0;
  let breathStart = performance.now();
  let headBaseTilt = 0;

  const size = () => (stage.clientWidth < 640 ? 0.56 : 0.8);
  const perch = (s = spot) => ({ x: stage.clientWidth * s, y: 1 });

  function draw(pose, tilt = 0, squash = 1, lift = 0) {
    for (const group of poses) group.classList.toggle("shown", group.dataset.pose === pose);
    root.style.transform = `translate(${at.x}px, ${at.y + lift}px)`;
    svg.style.transform = `scale(${facing * size()}, ${size() * squash}) rotate(${tilt}deg)`;
  }

  function showPuff() {
    if (still) return;
    puff.classList.remove("show");
    void puff.getBBox();
    puff.classList.add("show");
    setTimeout(() => puff.classList.remove("show"), 420);
  }

  function showChirp() {
    if (still) return;
    chirp.classList.remove("show");
    void chirp.getBBox();
    chirp.classList.add("show");
    setTimeout(() => chirp.classList.remove("show"), 820);
  }

  function setHeadTilt(deg) {
    headBaseTilt = deg;
    head.setAttribute("transform", deg ? `rotate(${deg} 10 -50)` : "");
  }

  function sit() {
    at = perch();
    draw("perch");
  }

  // Gentle breathing while perched.
  function startIdle() {
    if (still || breathFrame) return;
    const tick = (now) => {
      if (!flying) {
        const wave = Math.sin((now - breathStart) / 460);
        const ty = wave * 0.9;
        const sc = 1 - wave * 0.014;
        bodyGroup.setAttribute("transform", `translate(0 ${ty.toFixed(2)}) scale(1 ${sc.toFixed(3)})`);
      }
      breathFrame = requestAnimationFrame(tick);
    };
    breathFrame = requestAnimationFrame(tick);
    scheduleBlink();
    scheduleGlance();
  }

  function scheduleBlink() {
    if (still) return;
    clearTimeout(blinkTimer);
    blinkTimer = setTimeout(async () => {
      if (!flying) {
        eyelid.classList.add("closed");
        await nap(105);
        eyelid.classList.remove("closed");
        if (Math.random() < 0.25 && !flying) {
          await nap(120);
          eyelid.classList.add("closed");
          await nap(95);
          eyelid.classList.remove("closed");
        }
      }
      scheduleBlink();
    }, 2400 + Math.random() * 2800);
  }

  function scheduleGlance() {
    if (still) return;
    clearTimeout(glanceTimer);
    glanceTimer = setTimeout(async () => {
      if (!flying && performance.now() - lastWatchAt > 3000) {
        const prev = headBaseTilt;
        setHeadTilt(Math.random() < 0.5 ? -8 : 11);
        await nap(520 + Math.random() * 480);
        if (!flying && performance.now() - lastWatchAt > 3000) setHeadTilt(prev);
      }
      scheduleGlance();
    }, 3400 + Math.random() * 2800);
  }

  // Flies from one point to another in smooth goldfinch bounds.
  function fly(from, to, bounds, ms) {
    flying = true;
    bodyGroup.removeAttribute("transform");
    facing = Math.sign(to.x - from.x) || 1;

    return new Promise((done) => {
      let start;
      let last = from;

      requestAnimationFrame(function step(now) {
        start ??= now;
        const t = Math.min((now - start) / ms, 1);
        const along = 1 - (1 - t) ** 1.38;
        const phase = (t * bounds) % 1;
        const lift = Math.sin(phase * Math.PI) * 36 * (1 - t * 0.52);
        at = {
          x: from.x + (to.x - from.x) * along,
          y: from.y + (to.y - from.y) * along ** 1.12 - lift,
        };

        const slope = (Math.atan2(at.y - last.y, Math.abs(at.x - last.x) || 1) * 180) / Math.PI;
        const braking = to.y >= from.y - 24 && t > 0.84;
        const beating = phase < 0.64 || braking;
        const pose = braking ? "flare" : beating ? BEAT[Math.floor(now / 32) % BEAT.length] : "shut";
        draw(pose, braking ? -26 : Math.max(-28, Math.min(28, slope * 0.72)));
        last = at;

        if (t < 1) return requestAnimationFrame(step);
        flying = false;
        done();
      });
    });
  }

  async function settle() {
    at = perch();
    showPuff();
    draw("perch", 0, 0.83);
    await nap(65);
    draw("perch", 0, 1.06);
    await nap(65);
    draw("perch", 0, 0.98);
    await nap(55);
    draw("perch", 0, 1);

    // Quick wing tuck twitch
    wing.setAttribute("transform", "rotate(-8 4 -49)");
    await nap(75);
    wing.removeAttribute("transform");
    await nap(140);

    // Double tail flick
    for (let flick = 0; flick < 2; flick += 1) {
      tail.setAttribute("transform", "rotate(12 -18 -24)");
      await nap(70);
      tail.removeAttribute("transform");
      await nap(105);
    }
  }

  async function hopTo(newSpot) {
    if (flying || still) return;
    flying = true;
    setHeadTilt(0);
    const from = { ...at };
    const to = perch(newSpot);
    spot = newSpot;
    facing = Math.sign(to.x - from.x) || facing;
    showPuff();

    const duration = 260;
    await new Promise((done) => {
      let start;
      requestAnimationFrame(function step(now) {
        start ??= now;
        const t = Math.min((now - start) / duration, 1);
        const arc = Math.sin(t * Math.PI) * 26;
        at = { x: from.x + (to.x - from.x) * t, y: from.y + (to.y - from.y) * t };
        const pose = t > 0.2 && t < 0.72 ? "mid" : "perch";
        draw(pose, t > 0.15 && t < 0.8 ? -8 : 0, 1, -arc);
        if (t < 1) return requestAnimationFrame(step);
        done();
      });
    });

    flying = false;
    at = perch();
    draw("perch", 0, 0.88);
    await nap(65);
    draw("perch", 0, 1.03);
    await nap(60);
    draw("perch");
    tail.setAttribute("transform", "rotate(10 -18 -24)");
    await nap(75);
    tail.removeAttribute("transform");
  }

  // Just past the right edge of the viewport.
  const away = () => ({ x: innerWidth - stage.getBoundingClientRect().left + 64, y: -220 });
  const above = ({ x, y }) => ({ x: x + 6, y: y - 34 * size() });

  async function arrive() {
    if (still) return sit();
    await fly(away(), above(perch()), 3, 1900);
    await settle();
    startIdle();
  }

  function watch(clientX, clientY) {
    if (flying || still) return;
    lastWatchAt = performance.now();
    const box = root.getBoundingClientRect();
    facing = clientX < box.left ? -1 : 1;
    const down = Math.atan2(clientY - box.top, Math.abs(clientX - box.left) + 56);
    setHeadTilt(Math.round(Math.min(down * 15, 16)));
    draw("perch");
  }

  async function react(kind) {
    if (flying || still) return;
    if (kind === "alert") {
      flying = true;
      setHeadTilt(-10);
      showPuff();
      await new Promise((done) => {
        let start;
        requestAnimationFrame(function step(now) {
          start ??= now;
          const t = Math.min((now - start) / 260, 1);
          const hop = Math.sin(t * Math.PI) * 14;
          draw("perch", 0, t < 0.25 ? 0.86 : 1.04, -hop);
          if (t < 1) return requestAnimationFrame(step);
          done();
        });
      });
      flying = false;
      draw("perch");
      tail.setAttribute("transform", "rotate(15 -18 -24)");
      await nap(90);
      tail.removeAttribute("transform");
      await nap(140);
      setHeadTilt(15);
    } else if (kind === "happy") {
      showChirp();
      setHeadTilt(-12);
      wing.setAttribute("transform", "rotate(-10 4 -49)");
      draw("perch", 0, 1.06, -4);
      await nap(95);
      wing.removeAttribute("transform");
      setHeadTilt(6);
      draw("perch", 0, 0.96, 0);
      await nap(95);
      setHeadTilt(-8);
      draw("perch", 0, 1.03, -2);
      await nap(95);
      setHeadTilt(8);
      draw("perch");
    } else if (kind === "hop") {
      const next = spot > 0.72 ? 0.66 : spot < 0.56 ? 0.74 : spot + 0.08;
      await hopTo(Math.min(0.86, Math.max(0.54, next)));
    }
  }

  // Hovering triggers a nimble hop along the top bezel so the bird stays playful & visible.
  hit.addEventListener("pointerenter", () => {
    if (flying || still || hoveredRecently) return;
    hoveredRecently = true;
    setTimeout(() => {
      hoveredRecently = false;
    }, 550);
    const options = [0.46, 0.62, 0.76, 0.86].filter((p) => Math.abs(p - spot) > 0.1);
    const target = options[Math.floor(Math.random() * options.length)] ?? 0.76;
    hopTo(target);
  });

  // Clicking sends the finch on a joyful swoop off-screen and back.
  hit.addEventListener("click", async () => {
    if (flying || still) return;
    setHeadTilt(0);
    showChirp();
    showPuff();
    draw("perch", 0, 0.78);
    flying = true;
    await nap(90);
    await fly(above(at), away(), 2, 1050);
    flying = true;
    await nap(2200);
    spot = spot > 0.7 ? 0.62 : 0.84;
    await fly(away(), above(perch()), 3, 1750);
    await settle();
  });

  addEventListener("resize", () => {
    if (!flying) sit();
  });

  return { arrive, watch, react, still };
})();
