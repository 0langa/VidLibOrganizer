import { $, bytes, count, el } from './dom.js';

const { invoke, Channel } = window.__TAURI__.core;
export const call = invoke;

export function notify(text, isError = false) {
  $('#message-text').textContent = text;
  $('#message').classList.toggle('error', isError);
  $('#message').setAttribute('role', isError ? 'alert' : 'status');
  $('#message').hidden = false;
}
export const hideMessage = () => { $('#message').hidden = true; };

/** Do something and show what went wrong, if it did. */
export async function attempt(work) {
  try { return await work(); } catch (error) { notify(String(error), true); }
}

let busy = false;
const listeners = [];
export const isBusy = () => busy;
/** Called with whether something is running, each time that changes. */
export const onBusy = listener => listeners.push(listener);
function setBusy(value) {
  busy = value;
  listeners.forEach(listener => listener(value));
}

function showProgress({ label, done, total, bytes: isBytes, path }) {
  const number = isBytes ? bytes : count;
  $('#progress-title').textContent = label;
  $('#progress-count').textContent = total ? `${number(done)} of ${number(total)}` : done ? number(done) : '';
  $('#progress-path').textContent = path;
  const bar = $('#progress-bar');
  if (total) { bar.max = total; bar.value = done; } else bar.removeAttribute('value');
}

/** Run something that takes a while, and show on this page how far it is. */
export async function run(page, label, command, args) {
  if (busy) throw 'Something else is still running.';
  const progress = new Channel();
  progress.onmessage = showProgress;
  showProgress({ label, done: 0, total: 0, path: '' });
  page.querySelector('.progress-slot').append($('#progress'));
  $('#progress').hidden = false;
  $('#progress-cancel').disabled = false;
  hideMessage();
  setBusy(true);
  try {
    return await invoke(command, { ...args, progress });
  } finally {
    $('#progress').hidden = true;
    setBusy(false);
  }
}

$('#dismiss-message').addEventListener('click', hideMessage);
$('#progress-cancel').addEventListener('click', event => {
  event.currentTarget.disabled = true;
  invoke('cancel');
});
window.__TAURI__.event.listen('closing', () => {
  $('#progress-cancel').disabled = true;
  notify('Closing as soon as this step is done.');
});

/** Ask before doing something. Resolves to whether the answer was yes. */
export function confirm({ title, text, yes, files = [], danger = false }) {
  const dialog = $('#confirm');
  const more = files.length - 100;
  $('#confirm-title').textContent = title;
  $('#confirm-text').textContent = text;
  $('#confirm-files').replaceChildren(...files.slice(0, 100).map(file => el('li', {}, file)));
  if (more > 0) $('#confirm-files').append(el('li', { className: 'muted' }, `and ${count(more)} more`));
  $('#confirm-yes').textContent = yes;
  $('#confirm-yes').className = `button ${danger ? 'danger' : 'primary'}`;
  dialog.returnValue = '';
  dialog.showModal();
  return new Promise(resolve => {
    dialog.addEventListener('close', () => resolve(dialog.returnValue === 'yes'), { once: true });
  });
}
