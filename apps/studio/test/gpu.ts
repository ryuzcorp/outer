import type { Page } from "playwright";

/** Whether the browser really draws on a GPU, whatever its flags say. */
export const hasGpu = (page: Page): Promise<boolean> =>
  page.evaluate(() => {
    const gl = document.createElement("canvas").getContext("webgl");
    const info = gl?.getExtension("WEBGL_debug_renderer_info");

    return (
      gl !== null &&
      info !== null &&
      info !== undefined &&
      !/swiftshader|llvmpipe|software/iu.test(String(gl.getParameter(info.UNMASKED_RENDERER_WEBGL)))
    );
  });
