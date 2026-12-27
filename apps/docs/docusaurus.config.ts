import type { Config } from '@docusaurus/types';
import { themes as prismThemes } from 'prism-react-renderer';

const SENTRY_DNS = process.env.NEXT_PUBLIC_SENTRY_DNS || null;
const ALGOLIA_APP_ID = process.env.ALGOLIA_APP_ID || null;
const ALGOLIA_API_KEY = process.env.ALGOLIA_API_KEY || null;
const ALGOLIA_INDEX_NAME = process.env.ALGOLIA_INDEX_NAME || null;
const HAS_ALGOLIA_CREDENTIALS = ALGOLIA_APP_ID && ALGOLIA_API_KEY && ALGOLIA_INDEX_NAME;
require('dotenv').config();

const GITHUB_ONE = 'https://github.com/ever-co/one';

/** @type {import('@docusaurus/types').Config} */
const config: Config = {
	themes: [
		[
			'@easyops-cn/docusaurus-search-local',
			/** @type {import("@easyops-cn/docusaurus-search-local").PluginOptions} */
			{
				hashed: true,
				language: ['en'],
				highlightSearchTermsOnTargetPage: true,
				explicitSearchResultPath: true,
				docsRouteBasePath: '/',
				docsDir: '../../docs'
			}
		],
		'@docusaurus/theme-mermaid'
	],
	plugins: [
		SENTRY_DNS &&
			process.env.NODE_ENV === 'production' && [
				'docusaurus-plugin-sentry',
				{
					DSN: process.env.NEXT_PUBLIC_SENTRY_DNS
				}
			],
		[
			// Earlier slugs of these pages keep resolving, so older links still land.
			'@docusaurus/plugin-client-redirects',
			{
				redirects: [
					{ from: '/introduction', to: '/' },
					{ from: '/development', to: '/contributing' },
					{ from: '/platform/execution/compute', to: '/platform/compute' },
					{ from: '/platform/api-reference/introduction', to: '/api' },
					{ from: '/platform/api-reference/endpoint/health', to: '/api' },
					{ from: '/platform/api-reference/endpoint/webhooks-auth', to: '/api' },
					{ from: '/platform/api-reference/endpoint/webhooks-payments', to: '/api' }
				]
			}
		]
	],
	title: 'Ever One',
	tagline: 'The open-source, all-in-one platform for Ever apps',
	favicon: 'img/favicon.svg',
	url: 'https://one-docs.ever.co',
	baseUrl: '/',

	organizationName: 'ever-co',
	projectName: 'one',

	// Fail the docs build on a broken internal link so a bad cross-reference is caught in CI
	// (the build smoke), not shipped. Markdown-link checking stays a warning (below).
	onBrokenLinks: 'throw',
	markdown: {
		format: 'detect',
		mermaid: true,
		hooks: {
			onBrokenMarkdownLinks: 'warn'
		}
	},
	staticDirectories: ['static'],
	i18n: {
		path: 'i18n',
		defaultLocale: 'en',
		locales: ['en']
	},
	presets: [
		[
			'classic',
			/** @type {import('@docusaurus/preset-classic').Options} */
			{
				blog: false,
				docs: {
					sidebarPath: './sidebars.ts',
					path: '../../docs/',
					routeBasePath: '/',
					editUrl: `${GITHUB_ONE}/tree/develop/`
				},
				theme: {
					customCss: './src/css/custom.css'
				}
			}
		]
	],
	themeConfig:
		/** @type {import('@docusaurus/preset-classic').ThemeConfig} */
		{
			image: '/img/ever.svg',

			colorMode: {
				defaultMode: 'dark'
			},
			navbar: {
				style: 'dark',
				title: '',
				logo: {
					alt: 'Ever One',
					srcDark: '/img/ever.svg',
					src: 'img/ever-dark.svg'
				},
				items: [
					// Header nav menu intentionally empty (same as zero-docs.ever.co): the header is
					// logo · centered search · actions. GitHub stays (RightMenu reads it).
					{
						href: GITHUB_ONE,
						label: 'GitHub',
						position: 'right',
						className: 'header-github-link'
					}
				]
			},
			footer: {
				style: 'dark',
				logo: {
					src: '/img/ever.svg',
					height: 40
				},
				links: [
					{
						title: 'Docs',
						items: [
							{ label: 'Introduction', to: '/' },
							{ label: 'Quickstart', to: '/quickstart' },
							{ label: 'Self-hosting', to: '/self-hosting' },
							{ label: 'Platform', to: '/platform' },
							{ label: 'API Reference', to: '/api' },
							{ label: 'Billing', to: '/billing' }
						]
					},
					{
						title: 'Project',
						items: [
							{ label: 'Architecture', to: '/architecture' },
							{ label: 'Open source', to: '/open-source' },
							{ label: 'Roadmap', to: '/roadmap' },
							{ label: 'Contributing', to: '/contributing' },
							{ label: 'GitHub', href: GITHUB_ONE }
						]
					},
					{
						title: 'Ever',
						items: [
							{ label: 'Ever One™', href: 'https://labs.ever.co/one' },
							{ label: 'Manifesto', href: 'https://labs.ever.co/one/manifesto/' },
							{ label: 'Dashboard', href: 'https://one-app.ever.co' },
							{ label: 'Ever Zero™ docs', href: 'https://zero-docs.ever.co' },
							{ label: 'Ever Labs', href: 'https://labs.ever.co' }
						]
					}
				],
				copyright: `Copyright © 2026 Ever Co. LTD Released under the Apache License 2.0.`
			},
			algolia: HAS_ALGOLIA_CREDENTIALS
				? {
						appId: process.env.ALGOLIA_APP_ID,
						// Public API key: it is safe to commit it
						apiKey: process.env.ALGOLIA_API_KEY,
						indexName: process.env.ALGOLIA_INDEX_NAME,
						contextualSearch: true,
						replaceSearchResultPathname: undefined,
						searchParameters: {},
						searchPagePath: 'search',
						insights: false
					}
				: undefined,
			prism: {
				theme: prismThemes.github,
				darkTheme: prismThemes.dracula
			}
		},
	customFields: {
		footerData: {
			description:
				'Ever One™ — the open-source, all-in-one platform for Ever apps: teams, projects, deployments, observability and billing. Apache-2.0.',
			socialLinks: [
				{
					title: 'GitHub',
					href: GITHUB_ONE,
					icon: 'github'
				},
				{
					title: 'Discord',
					href: 'https://discord.gg/ever',
					icon: 'discord'
				}
			],
			companyInfo: {
				copyright: '© 2026 Ever Co. LTD All rights reserved.',
				disclaimer: 'Ever®, Ever One™ and Ever Zero™ are trademarks of Ever Co. LTD.',
				legalLinks: [
					{
						text: 'Apache License 2.0',
						href: `${GITHUB_ONE}/blob/develop/LICENSE`
					},
					{
						text: 'Source',
						href: GITHUB_ONE
					}
				]
			}
		}
	}
};

export default config;
