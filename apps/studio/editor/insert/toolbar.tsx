/** The insert bar over the canvas: elements on the left, new artboards in the menu. */

import { Menu, MenuContent, MenuItem, MenuTrigger } from "@ilha/ui-sdk/menu";
import { Tooltip, TooltipContent, TooltipTrigger } from "@ilha/ui-sdk/tooltip";
import * as stylex from "@stylexjs/stylex";
import type { ArtboardKind, ElementKind } from "areia/source";
import { button } from "coatx/button";
import { menuContent, menuItem } from "coatx/menu";
import { colors, shadows } from "coatx/tokens.stylex";
import { tooltipContent } from "coatx/tooltip";
import {
  Circle,
  Columns3,
  Ellipsis,
  Heading,
  Image,
  Link,
  Minus,
  Plus,
  RectangleHorizontal,
  Rows3,
  Square,
  Type,
} from "lucide";
import type { IconNode } from "lucide";

import { Icon } from "../icon.tsx";

const styles = stylex.create({
  bar: {
    alignItems: "center",
    backgroundColor: colors.card,
    borderColor: colors.border,
    borderRadius: 10,
    borderStyle: "solid",
    borderWidth: 1,
    // Above the zoom buttons where the canvas is too narrow for both.
    bottom: { default: 12, "@media (max-width: 1280px)": 56 },
    boxShadow: shadows.md,
    display: "flex",
    gap: 2,
    left: "50%",
    padding: 4,
    position: "absolute",
    transform: "translateX(-50%)",
    whiteSpace: "nowrap",
    zIndex: 11,
  },
  divider: { alignSelf: "stretch", backgroundColor: colors.border, marginInline: 2, width: 1 },
});

const iconButton = button({ size: "iconSm", variant: "ghost" });
const artboardButton = button({ size: "sm", variant: "ghost" });

const TOOLS: readonly (readonly [ElementKind, string, IconNode])[] = [
  ["text", "Text", Type],
  ["heading", "Heading", Heading],
  ["button", "Button", RectangleHorizontal],
  ["box", "Box", Square],
  ["row", "Row", Columns3],
  ["column", "Column", Rows3],
];

const MORE: readonly (readonly [ElementKind, string, IconNode])[] = [
  ["link", "Link", Link],
  ["circle", "Circle", Circle],
  ["line", "Line", Minus],
];

const SOUND = ["sound", "Sound"] as const;

const ARTBOARDS: readonly (readonly [ArtboardKind, string])[] = [
  ["page", "Page, 1440 × 1024"],
  ["image", "Image, 1080 × 1080"],
  ["video", "Video, 1920 × 1080, 5 s"],
];

export type MediaKind = "picture" | "sound";

export interface ToolbarProps {
  /** Null while there is no artboard to insert into. */
  readonly disabled: boolean;
  readonly onInsert: (kind: ElementKind) => void;
  readonly onArtboard: (kind: ArtboardKind) => void;
  readonly onMedia: (kind: MediaKind) => void;
}

export const InsertToolbar = ({ disabled, onInsert, onArtboard, onMedia }: ToolbarProps) => (
  <div
    {...stylex.attrs(styles.bar)}
    aria-label="Insert"
    data-insert=""
    onpointerdown={(event: PointerEvent) => event.stopPropagation()}
    role="toolbar"
  >
    {TOOLS.map(([kind, label, icon]) => (
      <Tooltip key={kind}>
        <TooltipTrigger
          aria-label={`Insert ${label.toLowerCase()}`}
          class={iconButton}
          data-insert-kind={kind}
          disabled={disabled}
          onclick={() => onInsert(kind)}
          type="button"
        >
          <Icon icon={icon} />
        </TooltipTrigger>
        <TooltipContent class={tooltipContent()}>{label}</TooltipContent>
      </Tooltip>
    ))}
    <Tooltip>
      <TooltipTrigger
        aria-label="Insert picture"
        class={iconButton}
        data-upload="picture"
        disabled={disabled}
        onclick={() => onMedia("picture")}
        type="button"
      >
        <Icon icon={Image} />
      </TooltipTrigger>
      <TooltipContent class={tooltipContent()}>Picture</TooltipContent>
    </Tooltip>
    <Menu>
      <MenuTrigger aria-label="More elements" class={iconButton} disabled={disabled}>
        <Icon icon={Ellipsis} />
      </MenuTrigger>
      <MenuContent class={menuContent()}>
        {MORE.map(([kind, label]) => (
          <MenuItem class={menuItem()} key={kind} onSelect={() => onInsert(kind)}>
            {label}
          </MenuItem>
        ))}
        <MenuItem class={menuItem()} key={SOUND[0]} onSelect={() => onMedia("sound")}>
          {SOUND[1]}
        </MenuItem>
      </MenuContent>
    </Menu>
    <div {...stylex.attrs(styles.divider)} aria-hidden="true" />
    <Menu>
      <MenuTrigger class={artboardButton}>
        <Icon icon={Plus} />
        Artboard
      </MenuTrigger>
      <MenuContent class={menuContent()}>
        {ARTBOARDS.map(([kind, label]) => (
          <MenuItem class={menuItem()} key={kind} onSelect={() => onArtboard(kind)}>
            {label}
          </MenuItem>
        ))}
      </MenuContent>
    </Menu>
  </div>
);
