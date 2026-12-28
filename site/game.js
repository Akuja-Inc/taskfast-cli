// SPDX-License-Identifier: MIT
// The 8-bit level: draws into a small 2D canvas. No DOM, so it can be drawn and checked in Node.
export function makeGame({ ctx, sprites, createCanvas }) {
  const VH = 180, GROUND = 150, ZONE = 440;
  let VW = 320;
  const C = { ink: '#2b3a47', orange: '#f3ab54', rust: '#c8673f', mint: '#9fd0b7', slate: '#598b93', cream: '#f4f1e9',
    paper: '#d5e0cc', gold: '#ffd257', amber: '#e79a32', red: '#d9534f', green: '#4fae6c', blue: '#58b7e8', white: '#ffffff' };

  /* 3x5 font */
  const G = { A: '.#.#.#####.##.#', B: '##.#.###.#.###.', C: '.###..#..#...##', D: '##.#.##.##.###.', E: '####..##.#..###', F: '####..##.#..#..',
    G: '.###..#.##.#.##', H: '#.##.#####.##.#', I: '###.#..#..#.###', J: '..#..#..##.#.#.', K: '#.##.###.#.##.#', L: '#..#..#..#..###', M: '#.########.##.#',
    N: '##.#.##.##.##.#', O: '.#.#.##.##.#.#.', P: '##.#.###.#..#..', Q: '.#.#.##.##.#.##', R: '##.#.###.#.##.#', S: '.###...#...###.',
    T: '###.#..#..#..#.', U: '#.##.##.##.####', V: '#.##.##.##.#.#.', W: '#.##.########.#', X: '#.##.#.#.#.##.#', Y: '#.##.#.#..#..#.', Z: '###..#.#.#..###',
    0: '####.##.##.####', 1: '.#.##..#..#.###', 2: '##...#.#.#..###', 3: '##...#.#...###.', 4: '#.##.####..#..#', 5: '####..##...###.',
    6: '.###..####.####', 7: '###..#..#.#..#.', 8: '####.#####.####', 9: '####.####..###.',
    '$': '.####.###.####.', '?': '##...#.#.....#.', '>': '#...#...#.#.#..', '!': '.#..#..#.....#.', '-': '......###......', '+': '....#.###.#....', '.': '.............#.' };
  const rect = (x, y, w, h, c) => { ctx.fillStyle = c; ctx.fillRect(Math.round(x), Math.round(y), w, h); };
  function text(s, x, y, color, k = 1, centre = true) {
    s = String(s).toUpperCase();
    let cx = Math.round(centre ? x - (s.length * 4 - 1) * k / 2 : x);
    for (const ch of s) { const g = G[ch]; if (g) for (let i = 0; i < 15; i++) if (g[i] === '#') rect(cx + i % 3 * k, y + Math.floor(i / 3) * k, k, k, color); cx += 4 * k; }
  }
  const box = (x, y, w, h, fill, line = C.ink) => { rect(x + 1, y, w - 2, h, line); rect(x, y + 1, w, h - 2, line); rect(x + 1, y + 1, w - 2, h - 2, fill); };
  function art(rows, x, y, pal, k = 1) { rows.forEach((r, j) => { for (let i = 0; i < r.length; i++) if (pal[r[i]]) rect(x + i * k, y + j * k, k, k, pal[r[i]]); }); }
  const STAR = ['.....k.....', '....kgk....', '....kgk....', 'kkkkgggkkkk', 'kgggkgkgggk', '.kggkgkggk.', '..kgggggk..', '..kggkggk..', '.kggk.kggk.', '.kkk...kkk.'];
  const COIN = ['..kkkk..', '.kggggk.', 'kggaaggk', 'kgagggak', 'kgagggak', 'kggaaggk', '.kggggk.', '..kkkk..'];
  const LOCK = ['..kkkk..', '.k....k.', '.k....k.', 'kkkkkkkk', 'kggggggk', 'kgggkggk', 'kgggkggk', 'kkkkkkkk'];
  const HEART = ['.rr.rr.', 'rrrrrrr', 'rrrrrrr', '.rrrrr.', '..rrr..', '...r...'];
  const BUG = ['k......k', '.k....k.', '..kkkk..', 'k.kwwk.k', '.krkkrk.', 'krrkkrrk', '.krkkrk.', 'k.kkkk.k'];
  const CARD = ['kkkkkkkkk', 'kpppppppk', 'kpsspssp k', 'kpppppppk', 'kpsssssp k', 'kpppppppk', 'kppppooo k', 'kpppppppk', 'kkkkkkkkk'].map(r => r.replace(' ', ''));
  const PAL = { k: C.ink, g: C.gold, a: C.amber, r: C.red, w: C.white, p: C.paper, s: C.slate, o: C.orange };

  /* sprites, with repainted faces for moods */
  function paint(img, fn) { const cv = createCanvas(img.width, img.height), g = cv.getContext('2d'); g.drawImage(img, 0, 0); const px = (x, y, c, w = 1, h = 1) => { g.fillStyle = c; g.fillRect(x, y, w, h); }; fn(px); return cv; }
  const pipFace = fn => paint(sprites.pip, px => { px(14, 16, C.orange, 11, 6); fn((x, y, w, h, c = '#2d3743') => px(x, y, c, w, h)); });
  const nadiaFace = fn => paint(sprites.nadia, px => { px(15, 17, C.ink, 12, 4); fn((x, y, w, h, c = C.mint) => px(x, y, c, w, h)); });
  const FACE = {
    pip: {
      happy: sprites.pip,
      frantic: pipFace(p => { for (const x of [14, 22]) { p(x, 16, 3, 3); p(x, 16, 1, 1, C.white); } p(18, 20, 3, 2); }),
      celebrate: pipFace(p => { for (const x of [14, 22]) { p(x, 17, 1, 1); p(x + 1, 16, 1, 1); p(x + 2, 17, 1, 1); } p(16, 19, 7, 1); p(17, 20, 5, 1); p(18, 21, 3, 1, '#d9534f'); }),
      thinking: pipFace(p => { p(14, 16, 2, 2); p(23, 16, 2, 2); p(17, 20, 5, 1); })
    },
    nadia: {
      focused: sprites.nadia,
      happy: nadiaFace(p => { for (const x of [15, 23]) { p(x, 19, 1, 1); p(x + 1, 18, 2, 1); p(x + 3, 19, 1, 1); } }),
      thinking: nadiaFace(p => { p(16, 17, 2, 2, C.gold); p(24, 19, 2, 1, C.gold); })
    }
  };

  /* actors and world */
  const actor = (x, speed) => ({ x, y: 0, vy: 0, speed, to: x, then: null, walk: 0, flip: false, mood: '', moodUntil: 0 });
  const pip = actor(100, 150), nadia = actor(230, 80);
  const zx = i => i * ZONE;
  const blocks = [['init', 0, 160], ['post', 1, 110], ['bid', 1, 185], ['accept', 1, 260], ['claim', 1, 335], ['peek', 2, 130], ['submit', 2, 270], ['approve', 3, 150]]
    .map(([id, z, x]) => ({ id, x: zx(z) + x, y: 70, hit: false, bump: 0 }));
  const WHO = { init: pip, post: pip, bid: nadia, accept: pip, claim: nadia, peek: pip, submit: nadia, approve: pip };
  let beat = 0, now = 0, cam = 0, calm = false, job = 'SORT 600 REVIEWS', done = new Set(), path = null;
  let shake = 0, flash = 0, pingAt = 0, flag = 0, star = null, spin = 0, jobs = [];
  const bits = [], pings = [], bugs = [];

  const spots = () => [[90, 210], [60 + 55 * Math.min(3, ['post', 'bid', 'accept', 'claim'].filter(x => done.has(x)).length), 0], [90, 260], [130, 230]][beat];
  function home() {
    let [p, n] = spots();
    if (beat === 1) n = Math.max(225, p + 110);
    pip.to = zx(beat) + p; nadia.to = zx(beat) + n;
  }
  const later = (s, fn) => jobs.push({ at: now + s, fn });
  function burst(x, y, colors, n, power = 90) { for (let i = 0; i < n; i++) bits.push({ x, y, vx: (Math.random() - 0.5) * power, vy: -Math.random() * power, g: 170, life: 0.9 + Math.random(), c: colors[i % colors.length], s: 2 }); }
  const CMD = { init: 'init', post: 'post', bid: 'bid create', accept: 'bid accept', held: 'task get', paid: 'task get', claim: 'task claim', peek: 'task get', submit: 'task submit', approve: 'task approve', message: 'message send', dispute: 'task dispute', remedy: 'task remedy', review: 'review create', both: 'discover' };
  const tags = [];
  function tag(cmd, x, y) { tags.length = 0; tags.push({ s: 'taskfast ' + cmd, x, y, life: 3 }); }
  function mood(a, m, s = 2.5) { a.mood = m; a.moodUntil = now + s; }
  function jump(a, v = 185) { if (a.y === 0) a.vy = v; }
  function hit(id) {
    const b = blocks.find(x => x.id === id), a = WHO[id];
    a.to = b.x - (a === pip ? 16 : 22) + 8;
    a.then = () => { jump(a); later(0.17, () => {
      b.hit = true; b.bump = 6; shake = 3;
      const item = { init: STAR, post: CARD, bid: COIN, accept: LOCK, claim: HEART, peek: COIN, submit: CARD, approve: COIN }[id];
      bits.push({ x: b.x + 8, y: b.y - 6, vx: 0, vy: -55, g: 80, life: 0.8, item }); tag(CMD[id], b.x + 8, 46); burst(b.x + 8, b.y, [C.gold, C.white, C.amber], 10);
      later(0.5, home);
    }); };
  }
  function act(name) {
    if (!WHO[name] && CMD[name]) tag(CMD[name], name === 'message' ? pip.x + 40 : name === 'review' ? nadia.x : (pip.x + nadia.x) / 2 + 20, 52);
    if (name === 'both') { jump(pip); jump(nadia, 150); mood(pip, 'happy', 4); mood(nadia, 'happy', 4); return; }
    if (name === 'oops') { shake = 4; mood(nadia, 'thinking', 1.6); return; }
    if (name === 'message') { for (let i = 0; i < 7; i++) later(i * 0.2, ping); return; }
    if (name === 'review') { star = { t: 0 }; spin = 1.2; mood(pip, 'celebrate', 4); mood(nadia, 'happy', 6); burst(pip.x + 16, 110, [C.gold, C.white], 24, 130); return; }
    if (name === 'dispute') { path = 'dispute'; shake = 6; bugs.length = 0; for (let i = 0; i < 4; i++) bugs.push({ x: zx(3) + 180 + i * 18, dir: i % 2 ? 1 : -1, dead: false }); mood(pip, 'frantic', 5); mood(nadia, 'thinking', 3); return; }
    if (name === 'remedy') { bugs.forEach((b, i) => later(0.2 + i * 0.45, () => { nadia.to = b.x - 12; jump(nadia, 150); later(0.3, () => { b.dead = true; shake = 3; burst(b.x + 4, GROUND - 4, [C.red, C.cream], 12); }); })); later(2.4, home); return; }
    if (name === 'approve') { flash = 0.7; spin = 1.4; mood(pip, 'celebrate', 6); mood(nadia, 'happy', 6); for (let i = 0; i < 6; i++) later(0.3 + i * 0.35, () => burst(zx(3) + 200 + Math.random() * 140, 40 + Math.random() * 50, [C.orange, C.mint, C.gold, C.red, C.blue], 26, 120)); }
    if (name === 'claim') later(1, () => mood(nadia, 'happy'));
    if (name === 'post') later(0.8, () => mood(nadia, 'thinking', 3));
    if (WHO[name]) hit(name);
  }
  function setBeat(i) {
    if (i === beat && now > 0) return;
    tags.length = 0;
    beat = i; jobs = []; pings.length = 0; home(); pip.then = nadia.then = null;
    for (const a of [pip, nadia]) if (Math.abs(a.to - a.x) > 90) a.x = a.to - Math.sign(a.to - a.x) * 90; // run in from nearby, not from off screen
    if (i === 1 && !done.has('post')) { pip.x = zx(1) - 90; cam = zx(1) - 40; later(0.1, () => jump(pip, 120)); }
  }
  function sync(d, p, except) { done = new Set(d); path = p; for (const b of blocks) b.hit = done.has(b.id) && b.id !== except; if (!done.has('approve')) { star = null; flag = 0; } if (!p) bugs.length = 0; }
  function ping() { pings.push({ x: pip.x + 26, y: GROUND - 44 - Math.random() * 14, vx: 115, vy: -30, hit: false, life: 2 }); jump(pip, 90); }

  function move(a, dt) {
    const d = a.to - a.x;
    if (Math.abs(d) > 1.5) { const s = Math.min(Math.abs(d), a.speed * dt * (Math.abs(d) > 120 ? 1.8 : 1)); a.x += Math.sign(d) * s; a.walk += dt; a.flip = d < 0; if (a === pip && a.y === 0 && Math.random() < dt * 30) bits.push({ x: a.x + (d > 0 ? 6 : 26), y: GROUND - 2, vx: -Math.sign(d) * 25, vy: -20, g: 40, life: 0.45, c: '#d9c3a0', s: 3 }); }
    else { a.x = a.to; a.walk = 0; a.flip = false; if (a.then) { const f = a.then; a.then = null; f(); } }
    if (a.y || a.vy) { a.y += a.vy * dt; a.vy -= 600 * dt; if (a.y <= 0) { a.y = 0; a.vy = 0; } }
  }
  function update(t, dt) {
    now = t;
    const due = jobs.filter(j => j.at <= now); jobs = jobs.filter(j => j.at > now); due.forEach(j => j.fn());
    move(pip, dt); move(nadia, dt);
    const left = Math.min(pip.x, nadia.x), right = Math.max(pip.x + 40, nadia.x + 44, beat === 3 ? zx(3) + 366 : 0);
    const aim = Math.max(0, right - left < VW - 20 ? (left + right) / 2 - VW / 2 : beat === 3 ? Math.min(pip.x - 6, zx(3) + 370 - VW) : (pip.x + 20) - VW * 0.3);
    cam += (aim - cam) * (calm ? 1 : 1 - Math.pow(0.004, dt));
    for (const b of blocks) b.bump = Math.max(0, b.bump - 30 * dt);
    shake = Math.max(0, shake - 14 * dt); flash = Math.max(0, flash - 1.6 * dt); spin = Math.max(0, spin - dt);
    if (beat === 2 && !calm && !done.has('submit') && now > pingAt) { ping(); pingAt = now + 1.1; }
    if (beat === 3 && done.has('approve')) flag = Math.min(1, flag + dt * 0.8);
    if (star) star.t = Math.min(1, star.t + dt * 0.9);
    const shieldX = nadia.x - 18;
    for (let i = pings.length - 1; i >= 0; i--) {
      const p = pings[i]; p.life -= dt; p.x += p.vx * dt; p.y += p.vy * dt;
      if (!p.hit && p.x > shieldX - 8) { p.hit = true; p.vx = -60; p.vy = -90; shake = Math.max(shake, 1.5); burst(shieldX, p.y, [C.white, C.paper], 6, 60); }
      if (p.hit) p.vy += 260 * dt;
      if (p.life <= 0) pings.splice(i, 1);
    }
    for (const b of bugs) if (!b.dead) { b.x += b.dir * 16 * dt; if (b.x < zx(3) + 176 || b.x > zx(3) + 240) b.dir *= -1; }
    for (let i = tags.length - 1; i >= 0; i--) if ((tags[i].life -= dt) <= 0) tags.splice(i, 1);
    for (let i = bits.length - 1; i >= 0; i--) { const p = bits[i]; p.life -= dt; p.x += p.vx * dt; p.y += p.vy * dt; p.vy += p.g * dt; if (p.life <= 0) bits.splice(i, 1); }
  }

  /* drawing */
  const SKY = [['#9fd8ee', '#f8e9cf'], ['#ffd9a0', '#f8e9cf'], ['#2f3561', '#6b5b95'], ['#ffc2a1', '#ffe9c4']];
  function backdrop() {
    const [top, low] = SKY[Math.max(0, Math.min(3, Math.round(cam / ZONE)))];
    rect(0, 0, VW, VH, top); for (let i = 0; i < 6; i++) rect(0, 70 + i * 13, VW, 13, i > 2 ? low : top); for (let x = 0; x < VW; x += 2) rect(x, 108, 1, 1, top);
    const night = top === '#2f3561';
    if (night) for (let i = 0; i < 40; i++) rect((i * 83 - cam * 0.05) % VW + (i * 83 - cam * 0.05 < 0 ? VW : 0), (i * 37) % 80 + 18, 1, 1, i % 5 ? C.cream : C.gold);
    for (let i = -1; i < 14; i++) { const x = i * 150 - cam * 0.2, y = 28 + (i * 29 % 30); if (x < -60 || x > VW) continue; const c = night ? '#8b86b8' : C.white; rect(x, y + 6, 42, 8, c); rect(x + 7, y + 2, 16, 4, c); rect(x + 20, y, 12, 6, c); rect(x + 4, y + 14, 34, 2, c); }
    for (let i = -1; i < 16; i++) { const x = i * 120 - cam * 0.45; if (x < -100 || x > VW) continue; const h = 28 + i * 17 % 22; for (let k = 0; k < h; k += 3) rect(x + (h - k) * 0 + k, GROUND - k - 3, Math.max(4, 90 - k * 2), 3, night ? '#3d4a70' : k % 6 ? '#8fc59a' : '#86bb92'); }
  }
  function ground() {
    const off = -((Math.round(cam) % 16) + 16) % 16;
    for (let x = off; x < VW; x += 16) {
      rect(x, GROUND, 16, 30, '#b9764a'); rect(x, GROUND, 16, 5, '#6fbf5f'); rect(x, GROUND + 5, 16, 1, '#3f7f45');
      for (const [dx, dy] of [[0, 14], [8, 22]]) { rect(x + dx, GROUND + dy, 8, 1, '#8d5434'); rect(x + dx, GROUND + dy - 7, 1, 7, '#8d5434'); }
    }
  }
  function scenery(sx) {
    const sign = (x, y, s) => { const w = s.length * 4 + 8; rect(x + w / 2 - 1, y + 11, 3, GROUND - y - 11, '#8d5434'); box(x, y, w, 13, '#e8c48a'); text(s, x + w / 2, y + 4, C.ink); };
    ['1 HOME', '2 THE BRIEF', '3 PING-PONG', '4 DELIVERY'].forEach((s, i) => sign(sx(zx(i) + 40), 122, s));
    const qx = sx(zx(1) + 356), words = job.split(' '), rows = [''];
    for (const w of words) { if ((rows.at(-1) + ' ' + w).trim().length > 14 && rows.at(-1)) rows.push(w); else rows[rows.length - 1] = (rows.at(-1) + ' ' + w).trim(); }
    if (done.has('post')) { rect(qx + 6, 110, 3, 40, '#8d5434'); rect(qx + 57, 110, 3, 40, '#8d5434'); box(qx, 80, 66, 34, C.paper); text('JOB $100', qx + 33, 83, C.rust); rows.slice(0, 3).forEach((r, i) => text(r.slice(0, 15), qx + 33, 92 + i * 7, C.ink)); }
    if (done.has('accept')) { const x = sx(zx(1) + 130); box(x, 124, 30, 26, C.gold); rect(x + 2, 132, 26, 1, C.amber); art(LOCK, x + 11, 134, PAL); text(done.has('paid') ? 'PAID' : done.has('held') ? '$80' : 'WAIT', x + 15, 126, C.ink); }
    // the delivery dock: a beacon that charges up when the work is approved
    const fx = sx(zx(3) + 296);
    rect(fx, 70, 6, 80, C.ink); for (let i = 0; i < 7; i++) rect(fx + 1, 140 - i * 10, 4, 7, flag * 7 > i ? C.green : '#8a949c');
    box(fx - 4, 58, 14, 12, flag === 1 ? C.gold : C.paper); if (flag === 1 && (calm || now % 0.8 < 0.5)) for (const [dx, dy] of [[-10, 63], [14, 63], [2, 52]]) rect(fx + dx, dy, 3, 3, C.gold);
    const cx = sx(zx(3) + 312);
    box(cx, 108, 56, 42, '#c9b8a0'); for (let i = 0; i < 7; i++) rect(cx + i * 8, 104, 8, 8, i % 2 ? C.cream : C.orange);
    box(cx + 12, 124, 32, 26, C.slate); for (let i = 0; i < 4; i++) rect(cx + 13, 129 + i * 5, 30, 1, C.ink); text('PAYOUT', cx + 28, 115, C.ink);
  }
  // command cubes: a floating terminal that runs when a robot bumps it
  function block(b, x) {
    const y = b.y - b.bump + (b.hit || calm ? 0 : Math.round(Math.sin(now * 3 + b.x) * 2));
    box(x - 1, y, 18, 15, b.hit ? '#8a949c' : C.slate);
    rect(x + 1, y + 2, 14, 11, C.ink);
    if (b.hit) { for (const [dx, dy] of [[4, 7], [5, 8], [6, 9], [7, 8], [8, 7], [9, 6], [10, 5]]) rect(x + dx, y + dy, 2, 2, C.green); }
    else { text('>', x + 6, y + 5, C.mint); if (calm || now % 1 < 0.55) rect(x + 9, y + 9, 4, 1, C.mint); }
  }
  function draw(a, sx) {
    const isPip = a === pip, walking = a.walk > 0;
    if (a.moodUntil && now > a.moodUntil) { a.mood = ''; a.moodUntil = 0; }
    const holding = isPip && beat === 1 && !done.has('post');
    let img;
    if (holding) img = sprites.pipWalk;
    else if (!isPip && walking && Math.floor(a.walk * 7) % 2) img = sprites.nadiaWalk;
    else if (isPip) img = FACE.pip[a.mood || (beat === 2 && !done.has('submit') ? 'frantic' : beat === 3 && done.has('approve') ? 'celebrate' : 'happy')];
    else img = FACE.nadia[a.mood || (beat === 3 && done.has('approve') ? 'happy' : 'focused')];
    const bob = calm ? 0 : walking ? Math.floor(a.walk * (isPip ? 14 : 7)) % 2 : Math.floor(now * (isPip ? 3.2 : 1.4)) % 2;
    let flip = a.flip;
    if (isPip && spin > 0 && !calm) flip = Math.floor(spin * 10) % 2 === 0;
    const x = sx(a.x), y = GROUND - img.height - Math.round(a.y) - (a.y ? 0 : bob) + (isPip ? 0 : 0);
    ctx.fillStyle = 'rgba(43,58,71,0.25)'; ctx.fillRect(x + 8, GROUND, img.width - 16, 2);
    if (flip) { ctx.save(); ctx.translate(x + img.width, y); ctx.scale(-1, 1); ctx.drawImage(img, 0, 0); ctx.restore(); }
    else ctx.drawImage(img, x, y);
    if (isPip && walking && !calm) for (let i = 0; i < 3; i++) rect(x + (flip ? 40 : -10) - i * 2, y + 22 + i * 7, 8, 1, C.white);
    return { x, y };
  }
  function bench(sx) {
    if (beat !== 2) return;
    const x = sx(nadia.x + 2);
    ctx.globalAlpha = 0.72;
    rect(x, 130, 50, 4, C.blue); rect(x + 3, 134, 3, 16, C.blue); rect(x + 44, 134, 3, 16, C.blue);
    for (let i = 0; i < 2; i++) { const y = 114 + (calm ? 0 : Math.round(Math.sin(now * 2 + i * 2) * 2)); rect(x + 6 + i * 24, y, 17, 12, C.blue); for (let r = 0; r < 4; r++) rect(x + 8 + i * 24, y + 2 + r * 2.5, 4 + Math.floor(now * 4 + r * 3 + i) % 9, 1, C.white); }
    ctx.globalAlpha = 1;
    if (done.has('submit')) return;
    const s = sx(nadia.x - 24), y = 94;
    box(s, y, 33, 27, C.red, C.white); text('DO', s + 17, y + 4, C.white); text('NOT', s + 17, y + 11, C.white); text('DISTURB', s + 17, y + 18, C.white);
  }
  function render() {
    const jolt = calm ? 0 : Math.round(Math.sin(now * 90) * shake);
    const sx = x => Math.round(x - cam) + jolt;
    ctx.imageSmoothingEnabled = false;
    backdrop(); ground(); scenery(sx);
    for (const b of blocks) if (b.x - cam > -20 && b.x - cam < VW + 20) block(b, sx(b.x));
    const P = draw(pip, sx), N = draw(nadia, sx);
    bench(sx);
    if (done.has('submit') && beat >= 2) { const x = N.x - 12, y = N.y + 22; box(x, y, 16, 21, C.paper); rect(x + 5, y - 2, 6, 3, C.slate); for (const [dx, dy] of [[3, 11], [5, 13], [7, 11], [9, 9], [11, 7]]) rect(x + dx, y + dy, 2, 2, C.green); }
    if (beat === 1 && done.has('post') && !done.has('claim')) art(CARD, N.x - 6, N.y + 26, PAL);
    if (star) { const x = P.x + 24 + (N.x + 16 - P.x - 24) * star.t, y = P.y + 16 + (N.y + 28 - P.y - 16) * star.t - Math.sin(star.t * Math.PI) * 45; art(STAR, Math.round(x), Math.round(y), PAL); if (star.t === 1) text('+5', x + 6, N.y - 8, C.ink, 2); }
    for (const b of bugs) if (!b.dead) art(BUG, sx(b.x), GROUND - 16 - (Math.floor(now * 6 + b.x) % 2), PAL, 2);
    if (bugs.some(b => !b.dead)) text('40 MISSING', sx(zx(3) + 190), 88, C.red, 2);
    for (const p of pings) { const x = sx(p.x), y = Math.round(p.y); box(x, y, 11, 11, C.orange); text('?', x + 5, y + 3, C.white); }
    for (const p of bits) { if (p.item) art(p.item, sx(p.x) - 4, Math.round(p.y) - 4, PAL); else rect(sx(p.x), p.y, p.s, p.s, p.c); }
    for (const t of tags) { const w = t.s.length * 4 + 7, x = Math.max(2, Math.min(VW - w - 2, sx(t.x) - w / 2)); box(Math.round(x), t.y, w, 13, C.ink, C.cream); text(t.s, x + w / 2 + 1, t.y + 4, C.gold); }
    if (flash > 0 && !calm) { ctx.globalAlpha = Math.min(0.7, flash); rect(0, 0, VW, VH, C.white); ctx.globalAlpha = 1; }
  }
  return {
    update, render, act, setBeat, sync, ping,
    resize: w => (VW = w), setCalm: v => (calm = v), setJob: s => (job = String(s).toUpperCase()),
    poke(x, y) { for (const [name, a] of [['pip', pip], ['nadia', nadia]]) { const l = a.x - cam; if (x > l && x < l + 44 && y > GROUND - 56 - a.y) { jump(a, 160); mood(a, name === 'pip' ? 'celebrate' : 'happy', 1.2); return name; } } return null; },
    hop: () => jump(pip),
    head: who => { const a = who === 'pip' ? pip : nadia; return { x: a.x - cam + (who === 'pip' ? 17 : 22), y: GROUND - (who === 'pip' ? 46 : 53) - a.y }; },
    state: () => ({ cam, beat, pings: pings.length, bits: bits.length, hit: blocks.filter(b => b.hit).map(b => b.id), bugs: bugs.filter(b => !b.dead).length, pip: pip.x, nadia: nadia.x, flag })
  };
}
