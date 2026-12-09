const icons = {
  sort: 'M4 6h16M4 12h11M4 18h6',
  duplicate: 'M9 9h11v11H9zM15 9V4H4v11h5',
  folder: 'M3 7V5a1 1 0 0 1 1-1h5l2 2h9a1 1 0 0 1 1 1v12a1 1 0 0 1-1 1H4a1 1 0 0 1-1-1V7Z',
  search: 'm21 21-5-5M18 10a8 8 0 1 1-16 0 8 8 0 0 1 16 0',
  undo: 'M9 14 4 9l5-5M4 9h10a6 6 0 0 1 0 12h-3',
  plus: 'M12 5v14M5 12h14',
  close: 'm6 6 12 12M6 18 18 6',
  download: 'M12 3v12m-5-5 5 5 5-5M4 17v4h16v-4',
};

export const $ = selector => document.querySelector(selector);

/** An element. Properties starting with "on" are events, unknown ones become attributes. */
export function el(tag, properties = {}, ...children) {
  const node = document.createElement(tag);
  for (const [name, value] of Object.entries(properties)) {
    if (name in node) node[name] = value;
    else if (value !== undefined) node.setAttribute(name, value);
  }
  node.append(...children);
  return node;
}

export function icon(name) {
  const svg = document.createElementNS('http://www.w3.org/2000/svg', 'svg');
  svg.setAttribute('viewBox', '0 0 24 24');
  svg.setAttribute('class', 'icon');
  svg.setAttribute('aria-hidden', 'true');
  const path = document.createElementNS(svg.namespaceURI, 'path');
  path.setAttribute('d', icons[name]);
  svg.append(path);
  return svg;
}

export const count = value => value.toLocaleString('en');
export const plural = (value, one, many = `${one}s`) => `${count(value)} ${value === 1 ? one : many}`;

export function bytes(value) {
  const units = ['bytes', 'KB', 'MB', 'GB', 'TB'];
  const unit = value ? Math.min(Math.floor(Math.log10(value) / 3), units.length - 1) : 0;
  return `${(value / 1000 ** unit).toLocaleString('en', { maximumFractionDigits: unit > 2 ? 1 : 0 })} ${units[unit]}`;
}

/** 75.2 seconds -> "1:15" */
export function duration(seconds) {
  const all = Math.round(seconds);
  const two = number => String(number).padStart(2, '0');
  const hours = Math.floor(all / 3600);
  const minutes = Math.floor(all / 60) % 60;
  return hours ? `${hours}:${two(minutes)}:${two(all % 60)}` : `${minutes}:${two(all % 60)}`;
}

/** Buttons to go through a long list. Empty if everything fits on one page. */
export function pager(target, page, size, total, go) {
  const pages = Math.ceil(total / size);
  target.replaceChildren();
  if (pages < 2) return;
  target.append(
    `${count(page * size + 1)} to ${count(Math.min((page + 1) * size, total))} of ${count(total)}`,
    el('button', { className: 'button small', type: 'button', disabled: page === 0, onclick: () => go(page - 1) }, 'Previous'),
    el('button', { className: 'button small', type: 'button', disabled: page === pages - 1, onclick: () => go(page + 1) }, 'Next'),
  );
}

/** A list of things that didn't work, and of those left alone on purpose, folded up. */
export function showProblems(details, problems, leftAlone = []) {
  details.hidden = !problems.length && !leftAlone.length;
  details.classList.toggle('only-left-alone', !problems.length);
  const title = [problems.length && plural(problems.length, 'problem'), leftAlone.length && 'what was left alone']
    .filter(Boolean).join(', and ');
  details.querySelector('summary').textContent = title.charAt(0).toUpperCase() + title.slice(1);
  details.querySelector('ul').replaceChildren(...[...problems, ...leftAlone].map(text => el('li', {}, text)));
}
