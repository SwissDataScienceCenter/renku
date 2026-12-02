import { themes as prismThemes } from "prism-react-renderer";
import type { Config } from "@docusaurus/types";
import type * as Preset from "@docusaurus/preset-classic";

// This runs in Node.js - Don't use client-side code here (browser APIs, JSX...)

const url = new URL(
  process.env.READTHEDOCS_CANONICAL_URL || "https://renku.readthedocs.io",
);
const versionSlug = process.env.READTHEDOCS_VERSION;

const algoliaConfig =
  process.env.ALGOLIA_APP_ID && process.env.ALGOLIA_API_KEY
    ? ({
        // The application ID provided by Algolia
        appId: process.env.ALGOLIA_APP_ID,

        // Public API key: it is safe to commit it
        apiKey: process.env.ALGOLIA_API_KEY,

        indexName: "renkulab docs",

        // Optional: see doc section below
        contextualSearch: !versionSlug,

        // Optional: Specify domains where the navigation should occur through window.location instead on history.push. Useful when our Algolia config crawls multiple documentation sites and we want to navigate with window.location.href to them.
        // externalUrlRegex: 'external\\.com|domain\\.com',

        // Optional: Replace parts of the item URLs from Algolia. Useful when using the same search index for multiple deployments using a different baseUrl. You can use regexp or string in the `from` param. For example: localhost:3000 vs myCompany.com/docs
        replaceSearchResultPathname: {
          from: "/en/[a-zA-Z0-9_-]+/",
          to: "/",
        },

        // Optional: Algolia search parameters
        searchParameters: {
          ...(versionSlug
            ? {
                facetFilters: ["language:en", `rtd_tag:${versionSlug}`],
              }
            : {}),
        },

        // Optional: path for search page that enabled by default (`false` to disable it)
        // searchPagePath: 'search',

        // Optional: whether the insights feature is enabled or not on Docsearch (`false` by default)
        insights: false,

        // Optional: whether you want to use the new Ask AI feature (undefined by default)
        // askAi: 'YOUR_ALGOLIA_ASK_AI_ASSISTANT_ID',

        //... other Algolia params
      } satisfies Preset.ThemeConfig["algolia"])
    : undefined;

const config: Config = {
  title: "Renku",
  tagline: "Connecting data, code, compute, and people.",
  favicon: "img/favicon.ico",

  // Future flags, see https://docusaurus.io/docs/api/docusaurus-config#future
  future: {
    // Improve compatibility with the upcoming Docusaurus v4
    v4: {
      removeLegacyPostBuildHeadAttribute: true,
      useCssCascadeLayers: true,
      siteStorageNamespacing: true,
      fasterByDefault: true,
      mdx1CompatDisabledByDefault: false, // TODO: Migrate to Strict MDX v3, see https://docusaurus.io/blog/releases/3.10#strict-mdx
    },
  },

  // Set the production url of your site here
  url: `http://${url.host}`,
  // Set the /<baseUrl>/ pathname under which your site is served
  // For GitHub pages deployment, it is often '/<projectName>/'
  baseUrl: url.pathname,

  // GitHub pages deployment config.
  // If you aren't using GitHub pages, you don't need these.
  organizationName: "SwissDataScienceCenter", // Usually your GitHub org/user name.
  projectName: "renku", // Usually your repo name.

  // GitHub pages deployment is broken when `trailingSlash` is left undefined
  trailingSlash: true,

  onBrokenLinks: "throw",

  markdown: {
    mermaid: true,
    hooks: {
      onBrokenMarkdownLinks: "warn",
    },
  },

  themes: ["@docusaurus/theme-mermaid"],

  plugins: [
    [
      "@docusaurus/plugin-client-redirects",
      {
        redirects: [
          {
            from: "/docs/users/sessions/environment",
            to: "/docs/users/compute/environment",
          },
          {
            from: "/docs/users/sessions/session-launcher",
            to: "/docs/users/compute/launcher",
          },
          {
            from: "/docs/users/sessions/session",
            to: "/docs/users/compute/session",
          },
          {
            from: "/docs/users/sessions/resource-pools-and-classes",
            to: "/docs/users/compute/resource-pools-and-classes",
          },
          {
            from: "/docs/users/sessions/alerts/high-memory-usage",
            to: "/docs/users/compute/alerts/high-memory-usage",
          },
          {
            from: "/docs/users/sessions/alerts/low-disk-space",
            to: "/docs/users/compute/alerts/low-disk-space",
          },
          {
            from: "/docs/users/sessions/alerts/session-restarted",
            to: "/docs/users/compute/alerts/session-restarted",
          },
          {
            from: "/docs/users/sessions/cscs-integration",
            to: "/docs/users/compute/session/guides/cscs-integration",
          },
          {
            from: [
              "/docs/users/sessions/guides/environments",
              "/docs/users/sessions/guides/add-session-launcher-to-project",
            ],
            to: "/docs/users/compute/session/guides/add-a-session-launcher-to-your-project",
          },
          {
            from: "/docs/users/sessions/guides/create-environment-for-your-session",
            to: "/docs/users/compute/environment",
          },
          {
            from: [
              "/docs/users/sessions/guides/create-environment-with-custom-packages-installed",
              "/docs/users/sessions/guides/environments/create-environment-with-custom-packages-installed",
            ],
            to: "/docs/users/compute/environment/guides/create-environment-with-custom-packages-installed",
          },
          {
            from: [
              "/docs/users/sessions/guides/create-environment-with-custom-packages-private-code-repository",
              "/docs/users/sessions/guides/environments/create-environment-with-custom-packages-private-code-repository",
            ],
            to: "/docs/users/compute/environment/guides/create-environment-with-custom-packages-private-code-repository",
          },
          {
            from: [
              "/docs/users/sessions/guides/use-your-own-docker-image-for-renku-session",
              "/docs/users/sessions/guides/environments/use-your-own-docker-image-for-renku-session",
            ],
            to: "/docs/users/compute/environment/guides/use-your-own-docker-image-for-renku-session",
          },
          {
            from: [
              "/docs/users/sessions/guides/install-packages-on-the-fly-in-your-session",
              "/docs/users/sessions/guides/environments/install-packages-on-the-fly-in-your-session",
            ],
            to: "/docs/users/compute/session/guides/install-packages-on-the-fly-in-your-session",
          },
          {
            from: "/docs/users/sessions/guides/connect-to-renku-session-from-your-local-vscode",
            to: "/docs/users/compute/session/guides/connect-to-renku-session-from-your-local-vscode",
          },
          {
            from: "/docs/users/sessions/guides/share-session-launch-link",
            to: "/docs/users/compute/session/guides/share-session-launch-link",
          },
          {
            from: "/docs/users/sessions/guides/select-compute-resources-for-session",
            to: "/docs/users/compute/guides/select-compute-resources-for-session",
          },
          {
            from: "/docs/users/sessions/guides/configure-session-secret",
            to: "/docs/users/compute/guides/configure-session-secret",
          },
          {
            from: "/docs/users/sessions/guides/handle-long-training-runs",
            to: "/docs/users/compute/job/guides/handle-long-training-runs",
          },
          {
            from: [
              "/docs/users/sessions/guides/set-up-shiny-app-launcher",
              "/docs/users/sessions/guides/create-custom-environment-and-launcher-for-shiny-app",
              "/docs/users/sessions/guides/create-streamlit-app",
              "/docs/users/compute/app/guides/set-up-shiny-app-launcher",
              "/docs/users/compute/app/guides/create-custom-environment-and-launcher-for-shiny-app",
              "/docs/users/compute/app/guides/create-streamlit-app",
            ],
            to: "/docs/users/compute/app",
          },
          {
            from: "/docs/users/use-cases/host-app",
            to: "/docs/users/compute/app/guides/host-app",
          },
          {
            from: "/docs/users/faq",
            to: "/docs/users/knowledge-base/faq",
          },
          {
            from: "/docs/users/use-cases/nexus_PHRT_Workshop_Materials",
            to: "/docs/users/use-cases/Demo-Workshop-Material",
          },
        ],
      },
    ],
  ],

  // Even if you don't use internationalization, you can use this field to set
  // useful metadata like html lang. For example, if your site is Chinese, you
  // may want to replace "en" with "zh-Hans".
  i18n: {
    defaultLocale: "en",
    locales: ["en"],
  },

  presets: [
    [
      "classic",
      {
        docs: {
          sidebarPath: "./sidebars.ts",
          // Please change this to your repo.
          // Remove this to remove the "edit this page" links.
          editUrl:
            "https://github.com/SwissDataScienceCenter/renku/tree/master/docs",
        },
        theme: {
          customCss: "./src/css/custom.css",
        },
        // Do not generate a sitemap if algolia is enabled
        sitemap: algoliaConfig ? false : {},
      } satisfies Preset.Options,
    ],
  ],

  themeConfig: {
    image: "img/renku-social-card.png",
    metadata: [
      ...(versionSlug
        ? [
            { name: "rtd_tag", content: versionSlug },
            { name: "docsearch:rtd_tag", content: versionSlug },
          ]
        : []),
    ],
    navbar: {
      title: "Docs",
      logo: {
        alt: "My Site Logo",
        src: "img/logo.svg",
      },
      items: [
        {
          type: "docSidebar",
          sidebarId: "users",
          position: "left",
          label: "For users",
        },
        {
          type: "docSidebar",
          sidebarId: "admins",
          position: "left",
          label: "For admins",
        },
        {
          href: "https://renkulab.io",
          label: "Renkulab",
          position: "right",
        },
        {
          href: "https://github.com/SwissDataScienceCenter/renku",
          label: "GitHub",
          position: "right",
        },
      ],
    },
    footer: {
      style: "dark",
      links: [
        {
          title: "Docs",
          items: [
            {
              label: "For users",
              to: "/docs/users",
            },
            {
              label: "For admins",
              to: "/docs/admins/architecture/services",
            },
          ],
        },
        {
          title: "Community",
          items: [
            {
              label: "Forum",
              href: "https://renku.discourse.group",
            },
            {
              label: "Chat (Gitter)",
              href: "https://gitter.im/SwissDataScienceCenter/renku",
            },
            {
              label: "Blog",
              href: "https://blog.renkulab.io",
            },
            {
              label: "Email",
              href: "mailto:hello@renku.io",
            },
          ],
        },
        {
          title: "Follow us",
          items: [
            {
              label: "Youtube",
              href: "https://www.youtube.com/@renkuio1503",
            },
            {
              label: "Mastodon",
              href: "https://fosstodon.org/@renku",
            },
          ],
        },
        {
          title: "About",
          items: [
            {
              label: "Renkulab.io",
              href: "https://renkulab.io",
            },
            {
              label: "Roadmap",
              href: "https://renku.notion.site/Roadmap-b1342b798b0141399dc39cb12afc60c9",
            },
            {
              label: "GitHub",
              href: "https://github.com/SwissDataScienceCenter/renku",
            },
          ],
        },
      ],
      copyright: `Copyright © ${new Date().getFullYear()} Swiss Data Science Center`,
    },
    prism: {
      theme: prismThemes.github,
      darkTheme: prismThemes.dracula,
    },
    ...(algoliaConfig ? { algolia: algoliaConfig } : {}),
  } satisfies Preset.ThemeConfig,
};

export default config;
