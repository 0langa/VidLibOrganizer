import { $, icon } from './dom.js';
import './sort.js';
import './finder.js';

document.querySelectorAll('[data-icon]').forEach(node => node.append(icon(node.dataset.icon)));

function show(view) {
  document.querySelectorAll('.page').forEach(page => { page.hidden = page.id !== `view-${view}`; });
  document.querySelectorAll('[data-view]').forEach(button => {
    if (button.dataset.view === view) button.setAttribute('aria-current', 'page');
    else button.removeAttribute('aria-current');
  });
}
document.querySelectorAll('[data-view]').forEach(button => button.addEventListener('click', () => show(button.dataset.view)));
show('sort');

// Reloading would lose track of what is running.
window.addEventListener('keydown', event => {
  if (event.key === 'F5' || (event.ctrlKey && event.key.toLowerCase() === 'r')) event.preventDefault();
});
window.addEventListener('contextmenu', event => {
  if (!event.target.closest('input, .mono, #message-text')) event.preventDefault();
});

window.__TAURI__.app.getVersion().then(version => { $('#version').textContent = `Version ${version}`; });
