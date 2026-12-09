import { $, el, icon, bytes, count, pager, plural, showProblems } from './dom.js';
import { attempt, call, confirm, isBusy, notify, onBusy, run } from './api.js';

const GROUPS_PER_PAGE = 20;

const page = $('#view-finder');
let folders = [];
let skipped = new Set(); // folders that aren't ticked
let result = null;
let groupPage = 0;
let selected = new Set(); // paths

// --- folders -----------------------------------------------------------------

function showFolders() {
  const locked = isBusy();
  for (const input of $('#finder-form').elements) input.disabled = locked;
  $('#finder-scan').disabled = locked || folders.every(path => skipped.has(path));
  $('#finder-folders').replaceChildren(...folders.map(path => el('div', { className: 'folder' },
    el('label', { className: 'mono' }, el('input', {
      type: 'checkbox', checked: !skipped.has(path), disabled: locked,
      onchange: event => { event.target.checked ? skipped.delete(path) : skipped.add(path); showFolders(); },
    }), path),
    el('button', { className: 'icon-button', type: 'button', disabled: locked, title: 'Take off this list', 'aria-label': `Take ${path} off this list`, onclick: () => save(folders.filter(other => other !== path)) }, icon('close')))));
  if (!folders.length) $('#finder-folders').append(el('p', { className: 'empty' }, 'Add the folders or drives your videos are on.'));
  $('#finder-result').querySelectorAll('button, input, select').forEach(control => { control.disabled = locked; });
}

const save = paths => attempt(async () => {
  folders = paths;
  showFolders();
  await call('save_libraries', { paths });
});

$('#finder-add').addEventListener('click', async () => {
  const path = await attempt(() => call('pick_folder', { title: 'Add a folder', start: folders.at(-1) }));
  if (path && !folders.some(other => other.toLowerCase() === path.toLowerCase())) save([...folders, path]);
});

// --- scanning ----------------------------------------------------------------

$('#finder-form').addEventListener('submit', event => {
  event.preventDefault();
  attempt(async () => {
    $('#finder-result').hidden = true;
    result = await run(page, 'Looking for videos', 'find_duplicates', {
      roots: folders.filter(path => !skipped.has(path)), mode: $('input[name=mode]:checked').value,
    });
    if (result.cancelled && !result.groups.length) return;
    selected = new Set();
    $('#finder-search').value = '';
    $('#finder-result').hidden = false;
    showResult();
    if (result.cancelled) notify('Stopped. This is what was found until then.');
  });
});

const spaceOf = group => group.size * (group.files.length - 1);

/** The groups that match the search, in the chosen order. */
function matching() {
  const wanted = $('#finder-search').value.trim().toLowerCase();
  const orders = {
    space: (a, b) => spaceOf(b) - spaceOf(a),
    count: (a, b) => b.files.length - a.files.length,
    name: (a, b) => a.files[0].name.localeCompare(b.files[0].name, undefined, { numeric: true }),
  };
  return result.groups.filter(group => group.files.some(file => file.path.toLowerCase().includes(wanted))).sort(orders[$('#finder-sort').value]);
}

function showResult(number = 0) {
  if (!result) return;
  const space = result.groups.reduce((sum, group) => sum + spaceOf(group), 0);
  const scanned = `${plural(result.files_scanned, 'video')}, ${bytes(result.bytes_scanned)}`;
  $('#finder-summary').textContent = result.groups.length
    ? `${bytes(space)} of extra copies in ${plural(result.groups.length, 'group')}`
    : `No identical files among ${scanned}`;
  $('#finder-toolbar').hidden = $('#finder-export').hidden = !result.groups.length;
  showProblems($('#finder-problems'), result.issues.map(issue => `${issue.path}\n${issue.message}`),
    result.discs.map(disc => `${disc}\nA DVD or Blu-ray. Its files only work together.`));
  const groups = matching();
  groupPage = Math.min(number, Math.max(0, Math.ceil(groups.length / GROUPS_PER_PAGE) - 1));
  $('#finder-groups').replaceChildren(...groups.slice(groupPage * GROUPS_PER_PAGE, (groupPage + 1) * GROUPS_PER_PAGE).map(showGroup));
  if (result.groups.length && !groups.length) $('#finder-groups').append(el('p', { className: 'empty' }, 'Nothing matches this search.'));
  pager($('#finder-pager'), groupPage, GROUPS_PER_PAGE, groups.length, next => {
    showResult(next);
    $('#finder-result').scrollIntoView({ block: 'start' });
  });
  showSelection();
}

function showGroup(group) {
  const marked = group.files.filter(file => selected.has(file.path)).length;
  return el('article', { className: 'set' },
    el('header', {}, el('strong', { className: 'grow ellipsis' }, group.files[0].name),
      el('span', { className: 'muted' }, `${count(group.files.length)} × ${bytes(group.size)}`)),
    ...group.files.map(file => {
      const isGoing = selected.has(file.path);
      const isLast = !isGoing && marked === group.files.length - 1;
      return el('div', { className: `file${isGoing ? ' goes' : ''}` },
        el('label', { title: isLast ? 'One copy has to stay.' : '' }, el('input', {
          type: 'checkbox', checked: isGoing, disabled: isLast,
          onchange: () => { isGoing ? selected.delete(file.path) : selected.add(file.path); showResult(groupPage); },
        }), el('span', { className: 'mono' }, file.path)),
        el('button', { className: 'icon-button', type: 'button', title: 'Show in its folder', 'aria-label': `Show ${file.name} in its folder`, onclick: () => attempt(() => call('reveal_file', { path: file.path })) }, icon('folder')));
    }));
}

const selectedFiles = () => result.groups.flatMap(group => group.files).filter(file => selected.has(file.path));
const sizeOf = files => files.reduce((sum, file) => sum + file.size, 0);

function showSelection() {
  const files = selectedFiles();
  $('#finder-bar').hidden = !files.length;
  $('#finder-bar-text').textContent = `${plural(files.length, 'file')} selected, ${bytes(sizeOf(files))}`;
}

$('#finder-search').addEventListener('input', () => showResult());
$('#finder-sort').addEventListener('change', () => showResult());
$('#finder-clear').addEventListener('click', () => { selected = new Set(); showResult(groupPage); });
$('#finder-select').addEventListener('click', () => {
  // The first one stays. It is in the folder that is highest up in the list.
  for (const group of matching()) group.files.forEach((file, n) => (n ? selected.add(file.path) : selected.delete(file.path)));
  showResult(groupPage);
});
$('#finder-export').addEventListener('click', () => attempt(async () => {
  const path = await call('export_report');
  if (path) notify(`Saved as ${path}`);
}));

// --- moving and deleting -----------------------------------------------------

async function remove(destination, question) {
  const files = selectedFiles();
  const paths = files.map(file => file.path);
  if (!await confirm({ ...question(files), files: paths })) return;
  const { completed, issues, cancelled } = await run(page, destination ? 'Moving' : 'Deleting', 'remove_copies', { paths, destination });
  const done = new Set(completed);
  for (const group of result.groups) group.files = group.files.filter(file => !done.has(file.path));
  result.groups = result.groups.filter(group => group.files.length > 1);
  selected = new Set([...selected].filter(path => !done.has(path)));
  showResult(groupPage);
  const problems = issues.map(issue => `${issue.path}\n    ${issue.message}`);
  const what = `${plural(completed.length, 'file')} ${destination ? 'moved' : 'deleted'}`;
  notify([`${cancelled ? 'Stopped. ' : ''}${what}${problems.length ? ', except for this:' : '.'}`, ...problems].join('\n'), problems.length > 0);
}

$('#finder-delete').addEventListener('click', () => attempt(async () => {
  const warning = await call('delete_warning', { paths: selectedFiles().map(file => file.path) });
  await remove(null, files => ({
    title: `Delete ${plural(files.length, 'file')}?`,
    text: [`${bytes(sizeOf(files))} go to the Recycle Bin. One copy of each stays where it is.`, warning].filter(Boolean).join('\n'),
    yes: 'Delete', danger: true,
  }));
}));
$('#finder-move').addEventListener('click', () => attempt(async () => {
  const destination = await call('pick_folder', { title: 'Move the selected files to', start: null });
  if (destination) await remove(destination, files => ({
    title: `Move ${plural(files.length, 'file')}?`, text: `${bytes(sizeOf(files))} go to ${destination}. One copy of each stays where it is.`, yes: 'Move',
  }));
}));

onBusy(() => { showFolders(); if (!isBusy()) showResult(groupPage); });
showFolders();
attempt(async () => { folders = await call('load_libraries'); showFolders(); });
