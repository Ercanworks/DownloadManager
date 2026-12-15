// Turns a pasted episode URL into a template: the numbers next to "sezon/season" and
// "bölüm/bolum/episode/ep" (before or after the word) become {season} and {episode}.
// Returns null when the episode number cannot be told apart.
const MG_SEASON = "sezon|sezonu|season|staffel|temporada";
const MG_EPISODE = "b[oö]l[uü]m[uü]?|episode|episod|ep|folge|capitulo";

function mgPlaceholder(key, digits) {
  return digits.length > 1 && digits.startsWith("0") ? `{${key}:${String(digits.length).padStart(2, "0")}}` : `{${key}}`;
}

function mgAutoTemplate(url) {
  let text;
  try { text = decodeURI(url.trim()); } catch { text = url.trim(); }
  if (/\{episode/.test(text)) return text;

  // s01e02 / S1E2 / s01.e02
  const se = /(^|[^a-z0-9])(s)(\d{1,3})([ ._-]?)(e)(\d{1,4})(?![0-9])/i;
  if (se.test(text)) {
    return text.replace(se, (_, pre, s, sn, sep, e, en) =>
      `${pre}${s}${mgPlaceholder("season", sn)}${sep}${e}${mgPlaceholder("episode", en)}`);
  }

  // 4x1 (season x episode), e.g. dizipal's /bolum/show-4x1
  const x = /(^|[^0-9a-z])(\d{1,3})x(\d{1,4})(?![0-9])/i;
  if (x.test(text)) {
    return text.replace(x, (_, pre, sn, en) => `${pre}${mgPlaceholder("season", sn)}x${mgPlaceholder("episode", en)}`);
  }

  const sep = "[-_. ]?";
  // The site writes the number either before the word everywhere ("1-sezon-2-bolum") or after
  // it everywhere ("sezon-1-bolum-2"); prefer the reading that finds both season and episode
  const readings = [];
  for (const before of [true, false]) {
    const wordRe = (words) => before
      ? new RegExp(`(?<![0-9])(\\d{1,4})(${sep})(${words})(?![a-zçğıöşü])`, "i")
      : new RegExp(`(?<![a-zçğıöşü])(${words})(${sep})(\\d{1,4})(?![0-9])`, "i");
    const swap = (str, re, key) => str.replace(re, (m, a, s, b) =>
      before ? `${mgPlaceholder(key, a)}${s}${b}` : `${a}${s}${mgPlaceholder(key, b)}`);
    if (!wordRe(MG_EPISODE).test(text)) continue;
    let out = swap(text, wordRe(MG_EPISODE), "episode");
    const withSeason = wordRe(MG_SEASON).test(out);
    if (withSeason) out = swap(out, wordRe(MG_SEASON), "season");
    readings.push({ out, withSeason });
  }
  return (readings.find((r) => r.withSeason) || readings[0])?.out ?? null;
}

if (typeof module !== "undefined") module.exports = { mgAutoTemplate };
