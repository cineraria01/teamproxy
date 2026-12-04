import { theme } from "herdr";

export type HexColor = `#${string}`;
export type ThemePalette = Record<string, HexColor>;

export function palette(): ThemePalette {
  return theme() as ThemePalette;
}

export function alpha(hex: HexColor, aa: string): HexColor {
  return `${hex}${aa}` as HexColor;
}
