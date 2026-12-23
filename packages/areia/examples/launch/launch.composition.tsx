import { Audio, Clip, composition } from "areia";

import { Hero } from "./hero.tsx";
import shore from "./shore.m4a";
import { Shores } from "./shores.tsx";

export default composition({
  duration: 4000,
  frameRate: 30,
  height: 720,
  name: "Launch",
  view: () => (
    <>
      <Hero
        headline="One island, three shores"
        subline="The same component ships as a website, an image and a video."
      />
      <Clip start={1500}>
        <Shores />
      </Clip>
      <Audio fadeIn={300} fadeOut={800} src={shore} volume={0.8} />
    </>
  ),
  width: 1280,
});
