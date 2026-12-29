/** What floats over the canvas: the insert bar and the way back to the layers. */

import * as stylex from "@stylexjs/stylex";
import type { ArtboardKind, ElementKind } from "areia/source";
import type { MediaKind } from "../insert/toolbar.tsx";
import { button } from "coatx/button";
import { PanelLeftOpen } from "lucide";

import { Icon } from "../icon.tsx";
import { InsertToolbar } from "../insert/toolbar.tsx";

const styles = stylex.create({
  openLayers: { left: 12, position: "absolute", top: 12, zIndex: 11 },
});

const openButton = button({ size: "iconSm", variant: "outline" });

export interface StageChromeProps {
  readonly layersOpen: boolean;
  readonly onShowLayers: () => void;
  readonly disabled: boolean;
  readonly onInsert: (kind: ElementKind) => void;
  readonly onArtboard: (kind: ArtboardKind) => void;
  readonly onMedia: (kind: MediaKind) => void;
}

export const StageChrome = (props: StageChromeProps) => (
  <>
    {props.layersOpen ? null : (
      <div {...stylex.attrs(styles.openLayers)}>
        <button
          aria-label="Show layers"
          class={openButton}
          onclick={props.onShowLayers}
          title="Show layers"
          type="button"
        >
          <Icon icon={PanelLeftOpen} />
        </button>
      </div>
    )}
    <InsertToolbar
      disabled={props.disabled}
      onArtboard={props.onArtboard}
      onInsert={props.onInsert}
      onMedia={props.onMedia}
    />
  </>
);
