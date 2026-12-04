declare module "gpui-base" {
  import type { Element, NativeElement } from "gpui-kit";

  export function h_flex(): NativeElement;
  export function v_flex(): NativeElement;

  export interface ScrollHandle {
    offset(): { x: number; y: number };
    set_offset(offset: { x: number; y: number }): void;
  }

  export const ScrollHandle: {
    new(): ScrollHandle;
  };

  export interface ScrollbarElement extends Element {
    vertical(): ScrollbarElement;
    horizontal(): ScrollbarElement;
  }

  export const Scrollbar: {
    new(handle: ScrollHandle): ScrollbarElement;
  };

  export const Button: {
    new(id: string): NativeElement;
  };
}
