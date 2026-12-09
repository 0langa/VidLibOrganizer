import { $, el, bytes, count, duration, pager, plural, showProblems } from './dom.js';
import { attempt, call, confirm, isBusy, notify, onBusy, run } from './api.js';

const SETS_PER_PAGE = 10;
const MOVES_PER_PAGE = 200;
const RECENT = 'recent-folders';

const page = $('#view-sort');
const folder = $('#sort-folder');
let info = null; // what is known about the folder
let sets = []; // the duplicates, each with its videos, best copy first
let setPage = 0;
let goes = new Set(); // indexes of the videos to delete
let lookedAt = new Set(); // sets you changed or confirmed
let pictures = new Map(); // index of a video -> a promise of its picture

// --- the folder --------------------------------------------------------------

const recent = () => JSON.parse(localStorage.getItem(RECENT) || '[]');

function remember(path) {
  const others = recent().filter(other => other.toLowerCase() !== path.toLowerCase());
  localStorage.setItem(RECENT, JSON.stringify([path, ...others].slice(0, 6)));
}

function showFolder() {
  const locked = isBusy() || looking;
  const undo = info?.undo;
  const ready = Boolean(info?.folder) && !info.refusal;
  for (const input of $('#sort-form').elements) input.disabled = locked;
  $('#sort-check').disabled = locked || !ready;
  $('#sort-refusal').hidden = !info?.refusal;
  $('#sort-refusal').textContent = info?.refusal ?? '';
  $('#sort-undo').hidden = !undo?.here;
  $('#sort-undo').lastElementChild.textContent = undo ? `Undo the run on ${when(undo)}` : '';
  $('#sort-undo-hint').textContent = undo && !undo.here ? `To undo the last run here, choose ${undo.started_in}. It was started there.` : '';
  $('#sort-recent').replaceChildren(...recent().filter(path => path !== info?.folder).map(path =>
    el('button', { className: 'chip mono', type: 'button', disabled: locked, title: path, onclick: () => choose(path) }, path)));
  // A button may be off for a reason of its own, like the last copy of a set. So only those that
  // the lock turned off are turned on again.
  for (const button of $('#sort-result').querySelectorAll('button')) {
    if (locked && !button.disabled) {
      button.disabled = true;
      button.dataset.locked = '';
    } else if (!locked && 'locked' in button.dataset) {
      button.disabled = false;
      delete button.dataset.locked;
    }
  }
}

const when = undo => new Date(undo.run * 1000).toLocaleString('en-GB', { day: 'numeric', month: 'short', hour: '2-digit', minute: '2-digit' });

let latest = 0;
let lookup = Promise.resolve(); // the last one, which may still be running
let looking = false; // while Undo looks the folder up once more

/** Switch to a folder and look up what is known about it. Until then, Check waits, unless the folder
 * was typed in: then a click on Check right after it has to work. */
function choose(path, typed = false) {
  lookup = lookUp(path, typed);
  return lookup;
}

async function lookUp(path, typed) {
  const mine = ++latest;
  looking = false;
  closeResult();
  // Until the answer is there, nothing may work on the folder from before.
  info = null;
  folder.value = path;
  $('#sort-undo').hidden = true;
  $('#sort-undo-hint').textContent = '';
  if (!typed) showFolder();
  const found = await attempt(() => call('sort_info', { folder: path }));
  if (mine !== latest) return; // another one was chosen meanwhile
  take(found);
}

/** Show what was looked up about the folder. */
function take(found) {
  info = found ?? null;
  if (info) folder.value = info.folder;
  if (info?.seconds != null) $('#sort-seconds').value = info.seconds;
  if (info?.recovered.length) notify(info.recovered.join('\n'), true);
  showFolder();
}

folder.addEventListener('change', () => choose(folder.value, true));
$('#sort-browse').addEventListener('click', async () => {
  const path = await attempt(() => call('pick_folder', { title: 'Choose the folder to sort', start: folder.value || recent()[0] }));
  if (path) choose(path);
});
for (const option of ['#sort-seconds', '#sort-compare']) $(option).addEventListener('change', closeResult);

// --- checking ----------------------------------------------------------------

function closeResult() {
  $('#sort-result').hidden = true;
  for (const picture of pictures.values()) picture.then(url => url && URL.revokeObjectURL(url));
  pictures = new Map();
  sets = [];
}

$('#sort-form').addEventListener('submit', event => {
  event.preventDefault();
  attempt(async () => {
    const mine = latest;
    await lookup; // typing a folder in looks it up already
    if (isBusy() || mine !== latest) return; // clicked twice, or another folder was chosen meanwhile
    if (folder.value !== info?.folder) await choose(folder.value);
    if (!info?.folder || info.refusal) return;
    closeResult();
    const path = info.folder;
    const check = await run(page, 'Looking for videos', 'sort_check', {
      folder: path, seconds: $('#sort-seconds').valueAsNumber, compare: $('#sort-compare').checked,
    });
    if (!check) return; // cancelled
    remember(path);
    if (!check.videos) {
      notify(['No videos here.', ...check.problems, ...check.notes].join('\n'));
      return;
    }
    // Those to look at come first.
    const isSure = set => set.videos.some(video => video.extra);
    sets = [...check.sets.filter(set => !isSure(set)), ...check.sets.filter(isSure)];
    goes = new Set(sets.flatMap(set => set.videos.filter(video => video.extra).map(video => video.index)));
    lookedAt = new Set();
    showProblems($('#sort-problems'), check.problems, check.notes);
    $('#sort-moves').open = false;
    showSets(0);
    await preview();
    $('#sort-result').hidden = false;
    $('#sort-result').scrollIntoView({ block: 'start' });
  });
});

/** What was chosen for the duplicates, the way the app wants it. */
function choice() {
  const staying = set => set.videos.map(video => video.index).filter(index => !goes.has(index));
  return { delete: [...goes], keep: sets.filter(set => lookedAt.has(set)).map(staying) };
}

async function preview(movePage = 0) {
  const { summary, deleted, deleted_bytes: size, warning, total, moves } = await call('sort_preview', { choice: choice(), start: movePage * MOVES_PER_PAGE });
  const seconds = $('#sort-seconds').value;
  const lines = [
    ['', summary.renamed, 'video gets a new name', 'videos get a new name'],
    ['part', summary.to_short, `of them goes into a short-videos folder (under ${seconds} seconds)`, `of them go into short-videos folders (under ${seconds} seconds)`],
    ['part', summary.out_of_short, 'of them comes back out of a short-videos folder', 'of them come back out of short-videos folders'],
    ['part', summary.out_of_duplicates, 'of them comes back from a duplicate-videos folder', 'of them come back from duplicate-videos folders'],
    ['', summary.other, 'other file goes into other-files', 'other files go into other-files'],
    ['', deleted, `duplicate goes to the Recycle Bin (${bytes(size)})`, `duplicates go to the Recycle Bin (${bytes(size)})`],
  ];
  const nothing = !total && !deleted && !lookedAt.size;
  $('#sort-summary').replaceChildren(...lines.filter(([, number]) => number).map(([className, number, one, many]) =>
    el('li', { className }, el('strong', {}, count(number)), number === 1 ? one : many)));
  if (warning) $('#sort-summary').append(el('li', { className: 'warning-text' }, el('strong'), warning));
  if (nothing) $('#sort-summary').append(el('li', {}, 'Nothing. Everything is sorted already.'));
  $('#sort-moves').hidden = !total;
  $('#sort-moves ol').replaceChildren(...moves.map(([old, now]) => el('li', {}, el('span', {}, old), el('span', {}, now))));
  pager($('#sort-moves .pager'), movePage, MOVES_PER_PAGE, total, next => attempt(() => preview(next)));
  $('#sort-bar').hidden = nothing;
  $('#sort-bar-text').textContent = deleted
    ? `${plural(deleted, 'copy goes', 'copies go')} to the Recycle Bin, then everything is sorted.`
    : 'You can undo this afterwards.';
}

// --- duplicates --------------------------------------------------------------

function showSets(number) {
  setPage = number;
  const videos = sets.reduce((sum, set) => sum + set.videos.length, 0);
  $('#sort-duplicates').hidden = !sets.length;
  $('#sort-duplicates-title').textContent = `${plural(sets.length, 'set')} of duplicates, ${count(videos)} videos`;
  $('#sort-sets').replaceChildren(...sets.slice(number * SETS_PER_PAGE, (number + 1) * SETS_PER_PAGE).map(showSet));
  pager($('#sort-sets-pager'), number, SETS_PER_PAGE, sets.length, next => {
    showSets(next);
    $('#sort-duplicates').scrollIntoView({ block: 'start' });
  });
}

/** Change what happens to a set. */
function decide(set, change) {
  change();
  lookedAt.add(set);
  showSets(setPage);
  attempt(preview);
}

function showSet(set) {
  const marked = set.videos.filter(video => goes.has(video.index)).length;
  const tag = marked ? `${plural(marked, 'copy goes', 'copies go')}`
    : lookedAt.has(set) ? 'All stay, and you won\'t be asked again' : 'Not sure if they are the same, have a look';
  const isUnsure = !marked && !lookedAt.has(set);
  const keepAll = el('button', {
    className: 'button small', type: 'button', disabled: !marked && lookedAt.has(set),
    onclick: () => decide(set, () => set.videos.forEach(video => goes.delete(video.index))),
  }, 'Keep all');
  return el('article', { className: 'set' },
    el('header', {}, el('span', { className: 'grow ellipsis' }, set.folder), el('span', { className: `tag${isUnsure ? ' unsure' : ''}` }, tag), keepAll),
    ...set.videos.map(video => showCopy(set, video, marked)));
}

function showCopy(set, video, marked) {
  const isGoing = goes.has(video.index);
  const isLast = !isGoing && marked === set.videos.length - 1;
  const facts = [
    video.width && `${video.width} × ${video.height}`, video.length && duration(video.length), bytes(video.size), !video.has_audio && 'no sound',
  ];
  const choose = (className, text, goesNow, disabled) => el('button', {
    className, type: 'button', disabled, title: disabled ? 'One copy has to stay.' : '', 'aria-pressed': String(isGoing === goesNow),
    onclick: () => decide(set, () => (goesNow ? goes.add(video.index) : goes.delete(video.index))),
  }, text);
  const strip = el('button', { className: 'strip', type: 'button', title: 'Play', 'aria-label': `Play ${video.name}`, onclick: () => attempt(() => call('play_video', { path: video.path })) }, '…');
  picture(video.index).then(url => strip.replaceChildren(url ? el('img', { src: url, alt: '' }) : 'No picture'));
  return el('div', { className: `copy${isGoing ? ' goes' : ''}` }, strip,
    el('div', { className: 'grow' }, el('strong', {}, video.name), el('span', { className: 'muted' }, facts.filter(Boolean).join(' · '))),
    el('div', { className: 'choice', role: 'group', 'aria-label': video.name }, choose('keep', 'Keep', false, false), choose('delete', 'Delete', true, isLast)));
}

// Four pictures at a time.
let lanes = Array(4).fill(Promise.resolve());
let lane = 0;
function picture(index) {
  if (!pictures.has(index)) {
    const mine = pictures;
    const load = async () => {
      if (mine !== pictures) return null; // of an earlier check
      const data = await call('sort_picture', { video: index });
      return data.byteLength ? URL.createObjectURL(new Blob([data], { type: 'image/jpeg' })) : null;
    };
    lane = (lane + 1) % lanes.length;
    pictures.set(index, lanes[lane] = lanes[lane].then(load).catch(() => null));
  }
  return pictures.get(index);
}

// --- sorting and undoing -----------------------------------------------------

$('#sort-cancel').addEventListener('click', closeResult);
$('#sort-start').addEventListener('click', () => attempt(async () => {
  const chosen = choice();
  const path = info.folder;
  let result;
  try {
    result = await run(page, 'Sorting', 'sort_start', { folder: path, choice: chosen });
  } finally {
    await choose(path);
  }
  const { cancelled, stopped, problems } = result;
  const what = cancelled ? 'Stopped. What was done until then can be undone.' : stopped ? 'Stopped because of a problem:' : problems.length ? 'Done, except for this:' : 'Done.';
  notify([what, ...problems].join('\n'), problems.length > 0);
}));

$('#sort-undo').addEventListener('click', () => attempt(async () => {
  if (folder.value !== info?.folder) return choose(folder.value);
  // Something may have changed since. Only then is a check that is shown out of date.
  const mine = ++latest;
  looking = true; // nothing else may start meanwhile
  showFolder();
  let found;
  try {
    found = await call('sort_info', { folder: info.folder });
  } finally {
    if (mine === latest) {
      looking = false;
      showFolder();
    }
  }
  if (mine !== latest || isBusy()) return;
  if (found.recovered.length || !found.undo?.here || found.undo.run !== info.undo?.run) {
    closeResult();
    return take(found);
  }
  info = found; // with the folders that are missing now
  showFolder();
  const { folder: path, undo } = info;
  const missing = undo.missing.length ? `\n\nThese folders aren't there any more. If you moved or renamed them, put them back first, or the old names are lost:\n${undo.missing.join('\n')}` : '';
  if (!await confirm({ title: 'Undo', text: `Put everything in ${path} back the way it was before the run on ${when(undo)}?\nDeleted copies come back from the Recycle Bin.${missing}`, yes: 'Undo' })) return;
  closeResult();
  let problems;
  try {
    problems = await run(page, 'Putting everything back', 'sort_undo', { folder: path, time: undo.run });
  } finally {
    await choose(path);
  }
  notify([problems.length ? 'Undone, except for this:' : 'Undone.', ...problems].join('\n'), problems.length > 0);
}));

onBusy(() => { showFolder(); if (!isBusy() && sets.length) showSets(setPage); });
choose(recent()[0] ?? '');
