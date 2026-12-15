// The one comment per pull request: a fixed marker, the bot as author, updated in place.

export const MARKER = '<!-- evorch:core-gui-visual:v1 -->';
export const BOT_LOGIN = 'github-actions[bot]';
const IMAGE_WIDTH = 320;

const short = (sha) => sha.slice(0, 12);

/** The comment of this tool: the bot's own, carrying the marker. A copy of the marker by someone else is not. */
export function isOurs(comment) {
  return comment.user?.login === BOT_LOGIN && comment.user?.type === 'Bot' && typeof comment.body === 'string' && comment.body.startsWith(MARKER);
}

export function findOurs(comments) {
  return comments.filter(isOurs).sort((a, b) => a.id - b.id);
}

function image(url, label) {
  return `<a href="${url}"><img src="${url}" width="${IMAGE_WIDTH}" alt="${label}"></a>`;
}

function comparison({ meta, pr, runUrl, baseRef }) {
  const sides = meta.baseline
    ? `base \`${baseRef}\` at \`${short(meta.before_sha)}\` (before) and merge result \`${short(meta.after_sha)}\` (after)`
    : `merge result \`${short(meta.after_sha)}\`; the capture tool is unavailable on base \`${baseRef}\` at \`${short(meta.before_sha)}\``;
  return `Comparison: ${sides}. Pull request head \`${short(pr.headSha)}\`. [Run](${runUrl}) (artifacts are available on the run page).`;
}

/**
 * @param report   the compare report (validated)
 * @param urlFor   (file name) => the public URL of an image
 */
export function renderResult({ report, meta, pr, runUrl, urlFor }) {
  const lines = [MARKER, '### GUI visual comparison', ''];
  const shown = report.entries.filter((entry) => entry.status !== 'unchanged');
  if (!report.baseline) {
    lines.push(`**No baseline**: all ${report.entries.length} screens are new because the capture tool is unavailable on the base (this does not mean there are no differences).`, '');
  } else if (shown.length === 0) {
    lines.push('No visual differences', '');
  } else {
    lines.push(`Changed screens: ${shown.length} / ${report.entries.length}`, '');
  }
  if (report.baseline && report.fixture_changed) {
    lines.push('The capture fixture itself changed (this includes intentional changes to displayed content).', '');
  }
  for (const entry of shown) {
    const title = { changed: `${entry.id} (${entry.changed_pixels.toLocaleString('en-US')} px changed)`, added: `${entry.id} (added)`, removed: `${entry.id} (removed)` }[entry.status];
    lines.push(`<details open><summary>${title}</summary>`, '');
    if (entry.status === 'changed') {
      lines.push('| Before | After | Diff |', '|---|---|---|');
      lines.push(`| ${image(urlFor(entry.before), 'Before')} | ${image(urlFor(entry.after), 'After')} | ${image(urlFor(entry.diff), 'Diff')} |`);
    } else if (entry.status === 'added') {
      lines.push(image(urlFor(entry.after), 'After'));
    } else {
      lines.push(image(urlFor(entry.before), 'Before'));
    }
    lines.push('', '</details>', '');
  }
  lines.push(comparison({ meta, pr, runUrl, baseRef: pr.baseRef }));
  return `${lines.join('\n')}\n`;
}

export function renderIrrelevant({ pr, runUrl }) {
  return `${[MARKER, '### GUI visual comparison', '', 'No visual differences (only out-of-scope changes)', '', `Pull request head \`${short(pr.headSha)}\`. [Run](${runUrl})`].join('\n')}\n`;
}

export function renderClosed({ runUrl }) {
  return `${[
    MARKER,
    '### GUI visual comparison',
    '',
    'This pull request was closed, so the published images have been deleted. Capture artifacts remain available from each run page for 7 days.',
    '',
    `[Last run](${runUrl})`,
  ].join('\n')}\n`;
}
