// The goldfinch. Small finches fly in bounds: a burst of wingbeats carries them
// up, then they shut their wings and drop for a moment. Every pose is drawn by
// hand and shown for a couple of frames, like a flip book.
const POSES = {
  perch: `<path class="leg" d="M1-10 3 0M-2 0h9M9-11 12 0M7 0h9"/><path class="plume tail" d="M-22-23-46 9l7 1 3-4 3 5 18-25z"/><path class="gold" d="M22-50C31-38 27-21 14-13 4-7-10-8-22-15c-3-2-5-4-5-6 6-11 12-23 18-33 5-9 8-13 14-16z"/><path class="plume" d="M3-49C-6-48-14-37-20-27-25-18-31-9-38-1c13-4 26-10 35-20C5-30 9-42 3-49z"/><path class="bar" d="M-9-36c5 3 9 6 11 11M-17-24c5 2 8 4 10 7"/><g class="head"><path class="beak" d="M25-65 38-58 26-54z"/><path class="gold" d="M27-59c0 8-6 14-14 14S0-51 0-59s6-14 14-14 13 6 13 14z"/><path class="plume" d="M27-62C25-71 19-74 13-73 9-73 6-71 4-69c7 1 14 3 23 7z"/><circle class="eye" cx="18.5" cy="-60" r="2"/></g>`,
  up: `<path class="plume far" d="M14-10C18-26 14-44 5-56c-9 11-13 28-9 46z"/><path class="plume" d="M-26-3-54-7l6 5-6 5 28 0z"/><path class="gold" d="M33-4C32-12 24-17 15-15-1-14-17-9-30-4c-2 2-2 4 0 5C-15 8 2 12 16 9 27 7 33 2 33-4z"/><path class="beak" d="M31-9 44-3 32 1z"/><path class="plume" d="M33-6C31-14 24-17 16-15c5 3 11 6 17 9z"/><circle class="eye" cx="25" cy="-5" r="2"/><path class="plume" d="M10-6C10-24-1-46-17-58c-7 16-5 38 6 54z"/><path class="bar" d="M-10-31c5 2 10 2 15-1M-9-18c5 2 11 1 16-2"/>`,
  mid: `<path class="plume far" d="M12-10C6-22-8-32-24-35c0 10 6 20 16 26z"/><path class="plume" d="M-26-3-54-7l6 5-6 5 28 0z"/><path class="gold" d="M33-4C32-12 24-17 15-15-1-14-17-9-30-4c-2 2-2 4 0 5C-15 8 2 12 16 9 27 7 33 2 33-4z"/><path class="beak" d="M31-9 44-3 32 1z"/><path class="plume" d="M33-6C31-14 24-17 16-15c5 3 11 6 17 9z"/><circle class="eye" cx="25" cy="-5" r="2"/><path class="plume" d="M10-5C2-19-22-32-44-32c4 14 18 26 32 30z"/><path class="bar" d="M-20-25c1 6 4 11 9 16M-10-20c1 5 4 9 8 12"/>`,
  down: `<path class="plume far" d="M15 0C19 14 17 26 11 36 2 28-3 16-3 3z"/><path class="plume" d="M-26-3-54-7l6 5-6 5 28 0z"/><path class="gold" d="M33-4C32-12 24-17 15-15-1-14-17-9-30-4c-2 2-2 4 0 5C-15 8 2 12 16 9 27 7 33 2 33-4z"/><path class="beak" d="M31-9 44-3 32 1z"/><path class="plume" d="M33-6C31-14 24-17 16-15c5 3 11 6 17 9z"/><circle class="eye" cx="25" cy="-5" r="2"/><path class="plume" d="M11-4C13 14 6 34-6 46-17 34-19 14-12-3z"/><path class="bar" d="M-14 16c7-2 14-2 21 1M-13 7c7-2 15-2 22 0"/>`,
  shut: `<path class="plume" d="M-26-3-54-7l6 5-6 5 28 0z"/><path class="gold" d="M33-4C32-12 24-17 15-15-1-14-17-9-30-4c-2 2-2 4 0 5C-15 8 2 12 16 9 27 7 33 2 33-4z"/><path class="beak" d="M31-9 44-3 32 1z"/><path class="plume" d="M33-6C31-14 24-17 16-15c5 3 11 6 17 9z"/><circle class="eye" cx="25" cy="-5" r="2"/><path class="plume" d="M10-7C-6-12-26-8-44-1-26 5-4 6 10-7z"/><path class="bar" d="M-8-8c1 4 0 7-2 10M-17-7c1 3 0 6-2 8"/>`,
};
const BEAT = ["up", "mid", "down", "mid"];

const finch = (() => {
  const root = document.querySelector("#finch");
  const stage = root.parentElement;
  const still = matchMedia("(prefers-reduced-motion: reduce)").matches;
  const nap = (ms) => new Promise((done) => setTimeout(done, ms));

  root.innerHTML = `<svg viewBox="-60 -80 120 100">${Object.entries(POSES)
    .map(([name, art]) => `<g class="pose" data-pose="${name}">${art}</g>`)
    .join("")}<rect class="hit" x="-30" y="-76" width="66" height="78"/></svg>`;
  const svg = root.firstElementChild;
  const head = svg.querySelector(".head");
  const tail = svg.querySelector(".tail");
  const poses = [...svg.querySelectorAll(".pose")];

  let at = { x: 0, y: 0 };
  let facing = -1;
  let spot = 0.8;
  let flying = false;

  const size = () => (stage.clientWidth < 640 ? 0.55 : 0.78);
  const perch = () => ({ x: stage.clientWidth * spot, y: 1 });

  function draw(pose, tilt = 0, squash = 1) {
    for (const group of poses) group.classList.toggle("shown", group.dataset.pose === pose);
    root.style.transform = `translate(${at.x}px, ${at.y}px)`;
    svg.style.transform = `scale(${facing * size()}, ${size() * squash}) rotate(${tilt}deg)`;
  }

  function sit() {
    at = perch();
    draw("perch");
  }

  // Flies from one point to another in a number of bounds.
  function fly(from, to, bounds, ms) {
    flying = true;
    facing = Math.sign(to.x - from.x) || 1;

    return new Promise((done) => {
      let start;
      let last = from;

      requestAnimationFrame(function step(now) {
        start ??= now;
        const t = Math.min((now - start) / ms, 1);
        const along = 1 - (1 - t) ** 1.35; // slows down on the way in
        const phase = (t * bounds) % 1;
        const lift = Math.sin(phase * Math.PI) * 34 * (1 - t * 0.55);
        at = { x: from.x + (to.x - from.x) * along, y: from.y + (to.y - from.y) * along ** 1.15 - lift };

        const slope = (Math.atan2(at.y - last.y, Math.abs(at.x - last.x) || 1) * 180) / Math.PI;
        const braking = to.y > from.y && t > 0.88;
        const beating = phase < 0.62 || braking;
        const pose = beating ? BEAT[Math.floor(now / 38) % 4] : "shut";
        draw(pose, braking ? -48 : Math.max(-28, Math.min(28, slope * 0.7)));
        last = at;

        if (t < 1) return requestAnimationFrame(step);
        flying = false;
        done();
      });
    });
  }

  async function settle() {
    at = perch();
    draw("perch", 0, 0.82);
    await nap(70);
    draw("perch", 0, 1.04);
    await nap(60);
    draw("perch");
    await nap(260);

    for (let flick = 0; flick < 2; flick += 1) {
      tail.setAttribute("transform", "rotate(11 -18 -24)");
      await nap(75);
      tail.removeAttribute("transform");
      await nap(110);
    }
  }

  // Just past the right edge of the screen.
  const away = () => ({ x: innerWidth - stage.getBoundingClientRect().left + 50, y: -230 });
  // In the air a pose hangs from the middle of the body, not from the feet.
  const above = ({ x, y }) => ({ x: x + 6, y: y - 34 * size() });

  async function arrive() {
    if (still) return sit();
    await fly(away(), above(perch()), 3, 2000);
    await settle();
  }

  // Birds don't ease. They look, hold still, then look again.
  function watch(clientX, clientY) {
    if (flying) return;
    const box = root.getBoundingClientRect();
    facing = clientX < box.left ? -1 : 1;
    const down = Math.atan2(clientY - box.top, Math.abs(clientX - box.left) + 60);
    head.setAttribute("transform", `rotate(${Math.round(Math.min(down * 14, 15))} 10 -50)`);
    draw("perch");
  }

  svg.querySelector(".hit").addEventListener("pointerenter", async () => {
    if (flying || still) return;
    head.removeAttribute("transform");
    draw("perch", 0, 0.8);
    flying = true;
    await nap(80);
    await fly(above(at), away(), 2, 1100);
    flying = true;
    await nap(3500);
    spot = spot > 0.7 ? 0.62 : 0.86;
    arrive();
  });

  addEventListener("resize", () => flying || sit());

  return { arrive, watch, still };
})();
