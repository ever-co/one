/// <reference types="vite/client" />

declare module "virtual:one-plugins" {
  import type { FrontendPlugin } from "@ever-one/plugin-sdk";

  const plugins: FrontendPlugin[];
  export default plugins;
}
