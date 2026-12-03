import { defineConfig } from "cypress";
import { TIMEOUTS } from "./config";

export default defineConfig({
  e2e: {
    // ? If we try to set up `baseUrl` here, process.env.BASE_URL isn't available
    specPattern: "cypress/e2e/**/*.{js,jsx,ts,tsx}",
    setupNodeEvents(on, config) {
      return {
        ...config,
        baseUrl: config.expose.BASE_URL || "https://dev.renku.ch",
      };
    },
  },
  env: {
    TEST_PASSWORD: process.env.TEST_PASSWORD,
  },
  expose: {
    BASE_URL: process.env.BASE_URL,
    TEST_EMAIL: process.env.TEST_EMAIL,
    TEST_FIRST_NAME: process.env.TEST_FIRST_NAME,
    TEST_LAST_NAME: process.env.TEST_LAST_NAME,
    TEST_USERNAME: process.env.TEST_USERNAME,
  },
  retries: {
    runMode: 2,
    openMode: 0,
  },
  defaultCommandTimeout: TIMEOUTS.standard,
  chromeWebSecurity: false,
  viewportWidth: 1280,
  viewportHeight: 960,
  video: true,
});
