export interface AudioProps {
  readonly src: string;
  /** When it starts, in ms from the start of the enclosing clip. */
  readonly start?: number;
  /** How long it plays, in ms. Without it, to the end of the clip or file. */
  readonly duration?: number;
  /** Where in the file to begin, in ms. */
  readonly offset?: number;
  /** From 0 to 1. */
  readonly volume?: number;
  readonly fadeIn?: number;
  readonly fadeOut?: number;
  /** Set by the editor's compiler. */
  readonly "data-areia-source"?: string;
}

/**
 * Sound for the video. A website shows nothing and plays nothing: a page that
 * makes noise by itself is unwelcome, and browsers block it.
 */
export const Audio = ({
  duration,
  fadeIn = 0,
  fadeOut = 0,
  offset = 0,
  src,
  start = 0,
  volume = 1,
  "data-areia-source": source,
}: AudioProps) => (
  // The source sits in a data attribute: the element never loads it, and Ilha
  // drops an inline `data:` URL from a real `src`, the form an imported file
  // takes in the editor.
  <audio
    data-areia-audio=""
    data-areia-src={src}
    data-areia-source={source}
    data-duration={duration}
    data-fade-in={fadeIn}
    data-fade-out={fadeOut}
    data-offset={offset}
    data-start={start}
    data-volume={volume}
  />
);
