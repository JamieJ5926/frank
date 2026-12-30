const NAMED_ENTITIES: Readonly<Record<string, string>> = {
  amp: "&",
  apos: "'",
  gt: ">",
  hellip: "\u2026",
  ldquo: "\u201c",
  lsquo: "\u2018",
  lt: "<",
  mdash: "\u2014",
  nbsp: " ",
  ndash: "\u2013",
  quot: '"',
  rdquo: "\u201d",
  rsquo: "\u2019",
};

const ENTITY = /&(#[xX]?[0-9a-fA-F]+|[a-zA-Z]+);/g;

const DROPPED_ELEMENTS =
  /<\s*(script|style|noscript|template|svg|head)\b[^>]*>[\s\S]*?<\s*\/\s*\1\s*>/gi;

const BLOCK_TAGS =
  /<\s*\/?\s*(?:p|div|br|li|ul|ol|tr|td|th|h[1-6]|section|article|header|footer|blockquote|pre|table|form|nav|aside|main|figure|figcaption|dl|dt|dd)\b[^>]*>/gi;

export function collapse(text: string): string {
  return text.replace(/\s+/g, " ").trim();
}

export function decodeEntities(text: string): string {
  return text.replace(ENTITY, (match: string, body: string) => {
    if (!body.startsWith("#")) {
      return NAMED_ENTITIES[body.toLowerCase()] ?? match;
    }
    const hex = body[1] === "x" || body[1] === "X";
    const digits = hex ? body.slice(2) : body.slice(1);
    const code = Number.parseInt(digits, hex ? 16 : 10);
    if (!Number.isInteger(code) || code <= 0 || code > 0x10ffff) {
      return match;
    }
    return String.fromCodePoint(code);
  });
}

export function documentTitle(html: string): string {
  const match = /<title[^>]*>([\s\S]*?)<\/title>/i.exec(html);
  return match === null ? "" : collapse(decodeEntities(match[1]));
}

export function htmlToText(html: string): string {
  const stripped = html
    .replace(/<!--[\s\S]*?-->/g, " ")
    .replace(DROPPED_ELEMENTS, " ")
    .replace(BLOCK_TAGS, "\n")
    .replace(/<[^>]*>/g, " ");
  return decodeEntities(stripped)
    .split("\n")
    .map(collapse)
    .filter((line) => line.length > 0)
    .join("\n");
}

export function truncateBytes(text: string, maxBytes: number): string {
  const bytes = new TextEncoder().encode(text);
  if (bytes.length <= maxBytes) {
    return text;
  }
  const decoder = new TextDecoder();
  let cut = decoder.decode(bytes.slice(0, maxBytes));
  while (cut.length > 0 && cut.endsWith("\uFFFD")) {
    cut = cut.slice(0, -1);
  }
  return `${cut}\n[truncated at ${maxBytes} bytes of ${bytes.length}]`;
}

export function isHtml(contentType: string, body: string): boolean {
  return (
    contentType.toLowerCase().includes("html") || /^\s*<(!doctype|html)/i.test(body)
  );
}
