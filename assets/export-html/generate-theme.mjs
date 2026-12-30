// Generates theme-dark.json: the palette the session HTML export embeds.
//
// Usage (REFERENCE_CHECKOUT is a pi-mono checkout at 746d995; node v22 runs the .ts sources directly):
//   REFERENCE_CHECKOUT=/path/to/pi-mono node assets/export-html/generate-theme.mjs
//
// Output: { themeVars, bodyBg, containerBg, infoBg }, with themeVars the CSS declarations
// that replace {{THEME_VARS}} in template.css. Rewritten on every run; a second run is byte-identical.
//
// Ported from pi-mono 746d995 (formulas copied, with the TS types removed):
//   resolveVarRefs, resolveThemeColors, withThemeTokenFallbacks: packages/coding-agent/src/modes/interactive/theme/theme.ts:79-119
//   getThemeExportColors: theme.ts:845-882, minus its catch: a broken palette fails here instead of falling back
//   deriveExportColors, its colour helpers: packages/coding-agent/src/core/export-html/index.ts:42-106
//   themeVars lines and body/container/info colours: index.ts:111-128 and 151-157
// Imported, not copied: colorToHex and parseColor (packages/tui/src/colors.ts) and THEME_TOKENS (theme-tokens.ts).

import { readFileSync, writeFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const referenceCheckout = process.env.REFERENCE_CHECKOUT;
if (!referenceCheckout) throw new Error("set REFERENCE_CHECKOUT to a pi-mono checkout at 746d995");

const root = resolve(referenceCheckout);
const themeDir = join(root, "packages/coding-agent/src/modes/interactive/theme");
const { colorToHex, parseColor } = await import(pathToFileURL(join(root, "packages/tui/src/colors.ts")).href);
const { THEME_TOKENS } = await import(pathToFileURL(join(themeDir, "theme-tokens.ts")).href);
const dark = JSON.parse(readFileSync(join(themeDir, "dark.json"), "utf8"));

const hex = (value) => {
	if (value === "") throw new Error("empty colour has no palette value; terminal defaults are not exported");
	return colorToHex(parseColor(value));
};

// theme.ts:79-95
function resolveVarRefs(value, vars, visited = new Set()) {
	if (typeof value === "number" || value === "" || value.startsWith("#") || /^ok(lch|hsl)\(/i.test(value)) {
		return value;
	}
	if (visited.has(value)) {
		throw new Error(`Circular variable reference detected: ${value}`);
	}
	if (!(value in vars)) {
		throw new Error(`Variable reference not found: ${value}`);
	}
	visited.add(value);
	return resolveVarRefs(vars[value], vars, visited);
}

// theme.ts:97-106
function resolveThemeColors(colors, vars = {}) {
	return Object.fromEntries(Object.entries(colors).map(([key, value]) => [key, resolveVarRefs(value, vars)]));
}

// theme.ts:108-121
function withThemeTokenFallbacks(values) {
	const resolved = { ...values };
	for (const [name, descriptor] of Object.entries(THEME_TOKENS)) {
		if (!("fallback" in descriptor)) continue;
		if (resolved[name] !== undefined) continue;
		const fallbackValue = resolved[descriptor.fallback];
		if (fallbackValue === undefined) {
			throw new Error(`Theme token ${name} has unresolved fallback ${descriptor.fallback}`);
		}
		resolved[name] = fallbackValue;
	}
	return resolved;
}

// theme.ts createTheme and Theme.colors: foreground tokens first, then backgrounds, each in theme-file order.
function resolvedPalette(themeJson) {
	const resolved = withThemeTokenFallbacks(resolveThemeColors(themeJson.colors, themeJson.vars ?? {}));
	const names = Object.keys(resolved);
	const ordered = [
		...names.filter((name) => THEME_TOKENS[name].slot === "foreground"),
		...names.filter((name) => THEME_TOKENS[name].slot === "background"),
	];
	return Object.fromEntries(ordered.map((name) => [name, hex(resolved[name])]));
}

// theme.ts:845-882
function themeExportColors(themeJson) {
	const vars = themeJson.vars ?? {};
	const exportHex = (value) => {
		if (value === undefined) return undefined;
		const resolved = resolveVarRefs(value, vars);
		if (typeof resolved === "number") return hex(resolved);
		if (resolved === "") return undefined;
		if (/^okhsl\(/i.test(resolved)) return hex(resolved);
		return resolved;
	};
	const section = themeJson.export ?? {};
	return {
		pageBg: exportHex(section.pageBg),
		cardBg: exportHex(section.cardBg),
		infoBg: exportHex(section.infoBg),
	};
}

// index.ts:43-70
function parseHexOrRgb(color) {
	const hexMatch = color.match(/^#([0-9a-fA-F]{2})([0-9a-fA-F]{2})([0-9a-fA-F]{2})$/);
	if (hexMatch) {
		return {
			r: Number.parseInt(hexMatch[1], 16),
			g: Number.parseInt(hexMatch[2], 16),
			b: Number.parseInt(hexMatch[3], 16),
		};
	}
	const rgbMatch = color.match(/^rgb\s*\(\s*(\d+)\s*,\s*(\d+)\s*,\s*(\d+)\s*\)$/);
	if (rgbMatch) {
		return {
			r: Number.parseInt(rgbMatch[1], 10),
			g: Number.parseInt(rgbMatch[2], 10),
			b: Number.parseInt(rgbMatch[3], 10),
		};
	}
	return undefined;
}

// index.ts:64-78
function getLuminance(r, g, b) {
	const toLinear = (c) => {
		const s = c / 255;
		return s <= 0.03928 ? s / 12.92 : ((s + 0.055) / 1.055) ** 2.4;
	};
	return 0.2126 * toLinear(r) + 0.7152 * toLinear(g) + 0.0722 * toLinear(b);
}

function adjustBrightness(color, factor) {
	const parsed = parseHexOrRgb(color);
	if (!parsed) return color;
	const adjust = (c) => Math.min(255, Math.max(0, Math.round(c * factor)));
	return `rgb(${adjust(parsed.r)}, ${adjust(parsed.g)}, ${adjust(parsed.b)})`;
}

// index.ts:81-106
function deriveExportColors(baseColor) {
	const parsed = parseHexOrRgb(baseColor);
	if (!parsed) {
		return {
			pageBg: "rgb(24, 24, 30)",
			cardBg: "rgb(30, 30, 36)",
			infoBg: "rgb(60, 55, 40)",
		};
	}

	const luminance = getLuminance(parsed.r, parsed.g, parsed.b);
	const isLight = luminance > 0.5;

	if (isLight) {
		return {
			pageBg: adjustBrightness(baseColor, 0.96),
			cardBg: baseColor,
			infoBg: `rgb(${Math.min(255, parsed.r + 10)}, ${Math.min(255, parsed.g + 5)}, ${Math.max(0, parsed.b - 20)})`,
		};
	}
	return {
		pageBg: adjustBrightness(baseColor, 0.7),
		cardBg: adjustBrightness(baseColor, 0.85),
		infoBg: `rgb(${Math.min(255, parsed.r + 20)}, ${Math.min(255, parsed.g + 15)}, ${parsed.b})`,
	};
}

const palette = resolvedPalette(dark);
const explicit = themeExportColors(dark);
const derived = deriveExportColors(palette.userMessageBg || "#343541");
const bodyBg = explicit.pageBg ?? derived.pageBg;
const containerBg = explicit.cardBg ?? derived.cardBg;
const infoBg = explicit.infoBg ?? derived.infoBg;

const themeVars = [
	...Object.entries(palette).map(([name, value]) => `--${name}: ${value};`),
	`--exportPageBg: ${bodyBg};`,
	`--exportCardBg: ${containerBg};`,
	`--exportInfoBg: ${infoBg};`,
].join("\n      ");

const here = dirname(fileURLToPath(import.meta.url));
writeFileSync(join(here, "theme-dark.json"), `${JSON.stringify({ themeVars, bodyBg, containerBg, infoBg }, null, "\t")}\n`);
