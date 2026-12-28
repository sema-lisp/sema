import { readFileSync } from 'node:fs'
import { join } from 'node:path'
import { fileURLToPath } from 'node:url'
import { defineConfig, type HeadConfig } from 'vitepress'
// Vendored copy of the canonical grammar in sema-lisp/vscode-sema (syntaxes/sema.tmLanguage.json)
import semaLang from './sema.tmLanguage.json' with { type: 'json' }
// Brand syntax theme — matches the hand-coded snippets + playground palette
// (gold keywords, green strings, orange numbers, cyan :keywords, dim parens).
import semaCodeTheme from './sema-code-theme.json' with { type: 'json' }
import { SITE, OG_WIDTH, OG_HEIGHT, OG_EXT, ogSlug, categoryFor } from './og.shared.mjs'
// Auto-generates /llms.txt (index) and /llms-full.txt (all docs) at build time,
// so they never go stale. Replaces the old hand-maintained public/llms*.txt.
import llmstxt from 'vitepress-plugin-llms'

// The version shown in the homepage hero. It was hardcoded in HomepageV2.vue and
// went stale on every release; scripts/generate-og.mjs reads the same value from
// Cargo.toml for the docs-card badge.
//
// SEMA_VERSION is required on Vercel. The project is CLI-deployed and uploads only
// `website/`, so the workspace Cargo.toml does not exist during a remote build —
// `jake site.deploy` passes the value with `--build-env`. Reading Cargo.toml is the
// local path (dev server, `jake site.build`), where the file is one level up.
function semaVersion(): string {
  const fromEnv = process.env.SEMA_VERSION?.trim()
  if (fromEnv) return fromEnv
  try {
    const cargo = readFileSync(
      fileURLToPath(new URL('../../Cargo.toml', import.meta.url)),
      'utf8',
    )
    return cargo.match(/^\s*version\s*=\s*"([^"]+)"/m)?.[1] ?? ''
  } catch {
    return ''
  }
}

const SEMA_VERSION = semaVersion()
const ORGANIZATION = { '@type': 'Organization', '@id': `${SITE}/#organization`, name: 'Sema', url: `${SITE}/` }
const DESCRIPTION_MIN = 110
const DESCRIPTION_MAX = 160

function sectionTitle(relativePath: string): string | undefined {
  if (!relativePath.startsWith('docs/') || relativePath.endsWith('/index.md')) return undefined
  if (relativePath.startsWith('docs/web/')) return 'Sema Web'
  const category = categoryFor(relativePath)
  return category === 'Documentation' ? undefined : `Sema ${category}`
}

function plainText(markdown: string): string {
  return markdown
    .replace(/!\[[^\]]*\]\([^)]*\)/g, '')
    .replace(/\[([^\]]+)\]\([^)]*\)/g, '$1')
    .replace(/<[^>]+>/g, '')
    .replace(/\*\*|__|`/g, '')
    .replace(/(^|\W)[*_]([^*_]+)[*_](?=\W|$)/g, '$1$2')
    .replace(/\s+/g, ' ')
    .trim()
}

function leadParagraphs(markdown: string): string[] {
  const paragraphs: string[] = []
  let current: string[] = []
  let fence = ''
  let containerDepth = 0
  let rawBlock = ''
  const flush = () => {
    if (current.length) paragraphs.push(plainText(current.join(' ')))
    current = []
  }
  for (const line of markdown.replace(/^---\n[\s\S]*?\n---\n/, '').split('\n')) {
    const trimmed = line.trim()
    if (rawBlock) {
      if (trimmed.includes(`</${rawBlock}>`)) rawBlock = ''
      continue
    }
    if (fence) {
      if (trimmed.startsWith(fence)) fence = ''
      continue
    }
    const fenceOpen = trimmed.match(/^(`{3,}|~{3,})/)
    if (fenceOpen) {
      flush()
      fence = fenceOpen[1]
      continue
    }
    if (/^:::+\s*\S/.test(trimmed)) {
      flush()
      containerDepth++
      continue
    }
    if (/^:::+\s*$/.test(trimmed)) {
      containerDepth = Math.max(0, containerDepth - 1)
      continue
    }
    if (containerDepth) continue
    const rawOpen = trimmed.match(/^<(script|style)\b/)
    if (rawOpen) {
      flush()
      if (!trimmed.includes(`</${rawOpen[1]}>`)) rawBlock = rawOpen[1]
      continue
    }
    if (!trimmed) {
      flush()
      continue
    }
    if (/^#{2,}\s/.test(trimmed)) break
    if (/^(#|<|\||>|[-*+] |\d+\. |\[\[toc\]\])/i.test(trimmed)) {
      flush()
      continue
    }
    current.push(trimmed)
  }
  flush()
  return paragraphs.filter(Boolean)
}

function clampDescription(text: string): string {
  if (text.length <= DESCRIPTION_MAX) return text
  let result = ''
  for (const sentence of text.split(/(?<=[.!?])\s+/)) {
    const next = result ? `${result} ${sentence}` : sentence
    if (next.length > DESCRIPTION_MAX) break
    result = next
  }
  if (result) return result
  const cut = text.slice(0, DESCRIPTION_MAX - 1)
  return `${cut.slice(0, cut.lastIndexOf(' '))}…`
}

function derivedDescription(markdown: string): string | undefined {
  let text = ''
  for (const paragraph of leadParagraphs(markdown).slice(0, 2)) {
    text = text ? `${text} ${paragraph}` : paragraph
    if (text.length >= DESCRIPTION_MIN) break
  }
  return text.length >= 40 ? clampDescription(text) : undefined
}

export default defineConfig({
  title: 'Sema',
  description: 'A Lisp with first-class LLM primitives, implemented in Rust.',
  appearance: 'force-dark',

  // Emit extensionless URLs (/docs/stdlib/csv) as the canonical form. The build
  // still writes csv.html files; Vercel (cleanUrls in vercel.json) serves the
  // clean path 200 and 308-redirects the .html form to it. Keeps internal links,
  // the sitemap, and per-page og:url/canonical (transformHead) all extensionless.
  cleanUrls: true,

  // <sema-*> are web components (e.g. <sema-code-typer>), not Vue components.
  vue: {
    template: {
      compilerOptions: {
        isCustomElement: (tag: string) => tag.startsWith('sema-'),
      },
    },
  },

  // Allow importing the built @sema/ui bundle + example sources from the repo root.
  vite: {
    // Inlined at build time so the hero version cannot go stale. Not themeConfig:
    // that type rejects unknown keys.
    define: { __SEMA_VERSION__: JSON.stringify(SEMA_VERSION) },
    server: { fs: { allow: ['../..'] } },
    plugins: [
      llmstxt({
        domain: 'https://sema-lang.com',
        title: 'Sema',
        description: 'A Scheme-like Lisp with runtime types for prompts, messages, conversations, tools, and agents, implemented in Rust.',
        // Surfaced at the top of llms.txt (before the table of contents): the
        // Fast-start rules + a link to the full agent page.
        details: [
          '**Coding agents: read [Sema for LLM agents](https://sema-lang.com/docs/for-agents.md) first** — a compact working guide to the rules most likely to cause incorrect generated code. The essentials:',
          '',
          '- New functions are slash-namespaced (`file/read`, `string/split`, `regex/match?`); predicates end in `?`; conversions use `->`. Legacy Scheme string ops are kept (`string-append`).',
          '- `nil` and `()` are distinct. Only `#f` and `nil` are falsy; `0`, `""`, and `()` are truthy.',
          '- Lists are contiguous immutable sequences (O(1) `nth`, O(n) `cons`); mutable bindings use `define` + `set!` (there is no `atom`/`swap!`).',
          '- Clojure-style surface: `:keywords`, `{:k v}` maps, `[1 2 3]` vectors, `#(* % %)` lambdas, `f"...${x}"` strings, `#"regex"` literals.',
          '- LLMs are language primitives: `llm/complete`, `deftool`/`agent/run`, `llm/extract`, cassettes, OpenTelemetry, vector store.',
          '',
          'The table of contents below indexes the full docs — fetch only the specific `/docs/**/*.md` pages you need, on demand. Do not load `/llms-full.txt` (the large full concatenation) into context.',
        ].join('\n'),
      }),
    ],
  },

  sitemap: {
    hostname: 'https://sema-lang.com',
    // /icons is an internal, unlinked manifest — keep it out of the sitemap.
    transformItems: (items) => items.filter((i) => !/(^|\/)icons(\.html)?$/.test(i.url))
  },

  head: [
    ['link', { rel: 'icon', href: '/favicon.ico', sizes: '32x32' }],
    ['link', { rel: 'icon', type: 'image/svg+xml', href: '/favicon.svg' }],
    ['link', { rel: 'apple-touch-icon', href: '/apple-touch-icon.png' }],
    ['link', { rel: 'alternate', type: 'text/plain', href: '/llms.txt', title: 'LLM-friendly documentation index' }],
    ['link', { rel: 'ai-catalog', type: 'application/ai-catalog+json', href: '/.well-known/ai-catalog.json' }],
    ['meta', { property: 'og:type', content: 'website' }],
    ['meta', { property: 'og:title', content: 'Sema — Agent-native Lisp for LLM Workflows' }],
    ['meta', { property: 'og:description', content: 'A Scheme-like Lisp where prompts are s-expressions, conversations are persistent data structures, and LLM calls are just another form of evaluation. Implemented in Rust.' }],
    ['meta', { property: 'og:url', content: 'https://sema-lang.com' }],
    ['meta', { property: 'og:image', content: `${SITE}/og/home.${OG_EXT}` }],
    ['meta', { property: 'og:image:width', content: String(OG_WIDTH) }],
    ['meta', { property: 'og:image:height', content: String(OG_HEIGHT) }],
    ['meta', { property: 'og:locale', content: 'en_US' }],
    ['meta', { property: 'og:site_name', content: 'Sema' }],
    ['meta', { name: 'twitter:card', content: 'summary_large_image' }],
    ['meta', { name: 'twitter:image', content: `${SITE}/og/home.${OG_EXT}` }],
    ['meta', { name: 'twitter:title', content: 'Sema — Agent-native Lisp for LLM Workflows' }],
    ['meta', { name: 'twitter:description', content: 'A Scheme-like Lisp where prompts are s-expressions, conversations are persistent data structures, and LLM calls are just another form of evaluation.' }],
    ['meta', { name: 'theme-color', content: '#c8a855' }],
    ['link', { rel: 'preload', href: '/fonts/cormorant-normal.woff2', as: 'font', type: 'font/woff2', crossorigin: '' }],
    ['link', { rel: 'preload', href: '/fonts/jetbrains-mono-normal.woff2', as: 'font', type: 'font/woff2', crossorigin: '' }],
    ['script', { src: 'https://analytics.ahrefs.com/analytics.js', 'data-key': 'qIVZDGpfYQL6+4W26miIww', async: '' }],
  ],


  themeConfig: {
    logo: { src: '/logo.svg', alt: 'Sema', width: 67, height: 24 },
    siteTitle: false,

    nav: [
      { text: 'Guide', link: '/docs/' },
      {
        text: 'Reference',
        items: [
          { text: 'Standard Library', link: '/docs/stdlib/' },
          { text: 'LLM & Agents', link: '/docs/llm/' },
          { text: 'Sema Web', link: '/docs/web/' },
          { text: 'CLI & Tooling', link: '/docs/cli' }
        ]
      },
      { text: 'Internals', link: '/docs/internals/architecture' },
      { text: 'Playground', link: 'https://sema.run', target: '_blank' }
    ],

    sidebar: {
      '/docs/stdlib/': [
        {
          text: 'Standard Library Reference',
          items: [
            { text: 'Overview', link: '/docs/stdlib/' }
          ]
        },
        {
          text: 'Core Types',
          collapsed: false,
          items: [
            { text: 'Math & Arithmetic', link: '/docs/stdlib/math' },
            { text: 'Strings & Characters', link: '/docs/stdlib/strings' },
            { text: 'Lists', link: '/docs/stdlib/lists' },
            { text: 'Vectors', link: '/docs/stdlib/vectors' },
            { text: 'Maps & HashMaps', link: '/docs/stdlib/maps' },
            { text: 'Predicates', link: '/docs/stdlib/predicates' },
            { text: 'Bytevectors', link: '/docs/stdlib/bytevectors' },
            { text: 'Typed Arrays', link: '/docs/stdlib/typed-arrays' },
            { text: 'Mutable Containers', link: '/docs/stdlib/mutable' }
          ]
        },
        {
          text: 'File & Data Formats',
          collapsed: true,
          items: [
            { text: 'File I/O & Paths', link: '/docs/stdlib/file-io' },
            { text: 'PDF Processing', link: '/docs/stdlib/pdf' },
            { text: 'CSV Parsing', link: '/docs/stdlib/csv' },
            { text: 'TOML Parsing', link: '/docs/stdlib/toml' },
            { text: 'Archives', link: '/docs/stdlib/archive' },
            { text: 'Diff & Patch', link: '/docs/stdlib/diff' },
            { text: 'Markdown & HTML', link: '/docs/stdlib/markup' }
          ]
        },
        {
          text: 'Networking & Web',
          collapsed: true,
          items: [
            { text: 'HTTP & JSON', link: '/docs/stdlib/http-json' },
            { text: 'Web Server', link: '/docs/stdlib/web-server' }
          ]
        },
        {
          text: 'System & Databases',
          collapsed: true,
          items: [
            { text: 'System', link: '/docs/stdlib/system' },
            { text: 'Processes & PTYs', link: '/docs/stdlib/process' },
            { text: 'Git', link: '/docs/stdlib/git' },
            { text: 'SQLite Database', link: '/docs/stdlib/sqlite' },
            { text: 'Key-Value Store', link: '/docs/stdlib/kv-store' },
            { text: 'Serial Ports', link: '/docs/stdlib/serial' },
            { text: 'PIO Assembler', link: '/docs/stdlib/pio' },
            { text: 'Regex Engine', link: '/docs/stdlib/regex' },
            { text: 'Crypto & Encoding', link: '/docs/stdlib/crypto' },
            { text: 'Secrets & Redaction', link: '/docs/stdlib/secret' },
            { text: 'Reflection & Diagnostics', link: '/docs/stdlib/reflect' },
            { text: 'Date & Time', link: '/docs/stdlib/datetime' },
            { text: 'Context Manager', link: '/docs/stdlib/context' },
            { text: 'Terminal', link: '/docs/stdlib/terminal' },
            { text: 'Playground & WASM', link: '/docs/stdlib/playground' }
          ]
        },
        {
          text: 'Concurrency & Streams',
          collapsed: true,
          items: [
            { text: 'Streams', link: '/docs/stdlib/streams' },
            { text: 'Concurrency', link: '/docs/stdlib/concurrency' },
            { text: 'Records', link: '/docs/stdlib/records' },
            { text: 'Text Processing', link: '/docs/stdlib/text-processing' }
          ]
        }
      ],

      '/docs/llm/': [
        {
          text: 'LLM Essentials',
          collapsed: false,
          items: [
            { text: 'Overview', link: '/docs/llm/' },
            { text: 'Completion & Chat', link: '/docs/llm/completion' },
            { text: 'Tools & Agents', link: '/docs/llm/tools-agents' },
            { text: 'Conversations', link: '/docs/llm/conversations' },
            { text: 'Agent Memory', link: '/docs/llm/memory' },
            { text: 'Prompts & Messages', link: '/docs/llm/prompts' },
            { text: 'Structured Extraction', link: '/docs/llm/extraction' }
          ]
        },
        {
          text: 'Going Further',
          collapsed: false,
          items: [
            { text: 'Providers', link: '/docs/llm/providers' },
            { text: 'Cost & Budgets', link: '/docs/llm/cost' },
            { text: 'Caching', link: '/docs/llm/caching' },
            { text: 'Resilience & Retry', link: '/docs/llm/resilience' },
            { text: 'Embeddings', link: '/docs/llm/embeddings' },
            { text: 'Vector Store & Math', link: '/docs/llm/vector-store' },
            { text: 'Cassettes', link: '/docs/llm/cassettes' }
          ]
        },
        {
          text: 'Observability',
          collapsed: false,
          items: [
            { text: 'Tracing & Metrics', link: '/docs/llm/observability' },
            { text: 'Backend Compatibility', link: '/docs/llm/otel-compat' }
          ]
        },
        {
          text: 'Cookbook',
          collapsed: false,
          items: [
            { text: 'Workflows', link: '/docs/llm/workflows' },
            { text: 'RAG: Retrieve & Rerank', link: '/docs/llm/rag' }
          ]
        }
      ],

      '/docs/internals/': [
        {
          text: 'Engine Internals',
          collapsed: false,
          items: [
            { text: 'Architecture', link: '/docs/internals/architecture' },
            { text: 'Build a Bytecode VM', link: '/docs/internals/build-a-bytecode-vm' },
            { text: 'Bytecode VM', link: '/docs/internals/bytecode-vm' },
            { text: 'Bytecode File Format', link: '/docs/internals/bytecode-format' },
            { text: 'Executable Format', link: '/docs/internals/executable-format' },
            { text: 'Evaluator & TCO', link: '/docs/internals/evaluator' },
            { text: 'Reader & Spans', link: '/docs/internals/reader' },
            { text: 'Fuzzing the VM', link: '/docs/internals/fuzzing' },
            { text: 'Performance', link: '/docs/internals/performance' },
            { text: 'Lisp Dialect Benchmark', link: '/docs/internals/lisp-comparison' },
            { text: 'Feature Comparison', link: '/docs/internals/feature-comparison' },
            { text: 'Glossary', link: '/docs/internals/glossary' }
          ]
        }
      ],

      '/docs/web/': [
        {
          text: 'Sema Web',
          collapsed: false,
          items: [
            { text: 'Overview', link: '/docs/web/' },
            { text: 'Getting Started', link: '/docs/web/getting-started' },
            { text: 'Dev Server', link: '/docs/web/dev-server' },
            { text: 'Building an App', link: '/docs/web/building-apps' },
            { text: 'Reactive State', link: '/docs/web/reactive-state' },
            { text: 'Components', link: '/docs/web/components' },
            { text: 'SIP Markup', link: '/docs/web/sip-markup' },
            { text: 'DOM API', link: '/docs/web/dom-api' },
            { text: 'Store', link: '/docs/web/store' },
            { text: 'Routing', link: '/docs/web/routing' },
            { text: 'Scoped CSS', link: '/docs/web/css' },
            { text: 'HTTP & Streams', link: '/docs/web/http' },
            { text: 'Async Resources', link: '/docs/web/resources' },
            { text: 'WebSockets', link: '/docs/web/websocket' },
            { text: 'LLM Integration', link: '/docs/web/llm' },
            { text: 'LLM Proxy', link: '/docs/web/llm-proxy' },
            { text: 'Diagnostics & Dev Mode', link: '/docs/web/diagnostics' },
            { text: 'Testing Components', link: '/docs/web/testing' },
            { text: 'Deployment', link: '/docs/web/deployment' },
            { text: 'Examples', link: '/docs/web/examples' },
          ],
        }
      ],

      '/docs/': [
        {
          text: 'Getting Started',
          collapsed: false,
          items: [
            { text: 'Introduction', link: '/docs/' },
            { text: 'Quickstart', link: '/docs/quickstart' },
            { text: 'Basic Syntax', link: '/docs/tutorial/basics' },
            { text: 'Functions & Scope', link: '/docs/tutorial/functions' },
            { text: 'Concurrency & Async', link: '/docs/tutorial/concurrency' }
          ]
        },
        {
          text: 'Language Reference',
          collapsed: false,
          items: [
            { text: 'Data Types', link: '/docs/language/data-types' },
            { text: 'Special Forms', link: '/docs/language/special-forms' },
            { text: 'Macros & Modules', link: '/docs/language/macros-modules' }
          ]
        },
        {
          text: 'Tooling & Workspace',
          collapsed: false,
          items: [
            { text: 'CLI Commands', link: '/docs/cli' },
            { text: 'Code Formatter', link: '/docs/formatter' },
            { text: 'Shell Completions', link: '/docs/shell-completions' },
            { text: 'Editor Integration', link: '/docs/editors' },
            { text: 'Language Server (LSP)', link: '/docs/lsp' },
            { text: 'Debugger (DAP)', link: '/docs/dap' },
            { text: 'MCP Server', link: '/docs/mcp' },
            { text: 'Notebooks', link: '/docs/notebook' },
            { text: 'Packages & Modules', link: '/docs/packages' }
          ]
        },
        {
          text: 'Integration & Embedding',
          collapsed: false,
          items: [
            { text: 'Migrating to 2.0', link: '/docs/migrating-to-2' },
            { text: 'Embedding in Rust', link: '/docs/embedding' },
            { text: 'Embedding in JavaScript', link: '/docs/embedding-js' }
          ]
        },
        {
          text: 'Sema Web',
          collapsed: false,
          items: [
            { text: 'Overview', link: '/docs/web/' },
            { text: 'Getting Started', link: '/docs/web/getting-started' }
          ]
        }
      ]
    },

    search: {
      provider: 'local',
    },

    socialLinks: [
      { icon: 'github', link: 'https://github.com/sema-lisp/sema' },
    ],

    outline: {
      level: [2, 3],
      label: 'On this page'
    },

    editLink: {
      pattern: 'https://github.com/sema-lisp/sema/edit/main/website/:path',
      text: 'Edit this page on GitHub'
    },

    lastUpdated: {
      text: 'Updated at',
      formatOptions: {
        dateStyle: 'medium',
        timeStyle: 'short'
      }
    },
  },

  srcExclude: ['**/node_modules/**'],

  transformPageData(pageData, { siteConfig }) {
    const suffix = sectionTitle(pageData.relativePath)
    if (suffix && pageData.frontmatter.titleTemplate === undefined) {
      pageData.titleTemplate = `:title | ${suffix}`
    }
    if (!pageData.frontmatter.description) {
      const source = readFileSync(join(siteConfig.srcDir, pageData.filePath), 'utf8')
      const description = derivedDescription(source)
      if (description) pageData.description = description
    }
  },

  // Per-page OpenGraph: point each page at its generated card
  // (public/og/<slug>.<ext>) and its canonical URL, replacing the global
  // defaults declared in `head`. Images are produced by scripts/generate-og.mjs.
  transformHead({ pageData, head }) {
    const rel = pageData.relativePath
    const img = `${SITE}/og/${ogSlug(rel)}.${OG_EXT}`

    // cleanUrls: extensionless canonical paths (no .html). Index pages map to
    // their directory; every other page is its path sans the .md extension.
    let path = rel.replace(/\.md$/, '')
    if (path === 'index') path = ''
    else if (path.endsWith('/index')) path = path.slice(0, -'/index'.length) + '/'
    const url = `${SITE}/${path}`

    const title = (pageData.frontmatter?.title as string) || pageData.title
    const description = (pageData.frontmatter?.description as string) || pageData.description

    const override: Record<string, string> = {
      'og:image': img,
      'og:image:width': String(OG_WIDTH),
      'og:image:height': String(OG_HEIGHT),
      'twitter:image': img,
      'og:url': url,
    }
    if (title) {
      override['og:title'] = title
      override['twitter:title'] = title
    }
    if (description) {
      override['og:description'] = description
      override['twitter:description'] = description
    }

    // VitePress *appends* whatever this hook returns to the existing `head`, so we
    // must return ONLY the new/override tags — returning the whole head array would
    // emit every global tag (fonts, favicon, analytics…) a second time. Drop the
    // placeholders we're overriding from `head` in place, then append the real ones.
    for (let i = head.length - 1; i >= 0; i--) {
      const [tag, attrs] = head[i] as [string, Record<string, string>]
      const key = attrs?.property || attrs?.name
      if (tag === 'link' && attrs?.rel === 'canonical') head.splice(i, 1)
      else if (tag === 'meta' && key in override) head.splice(i, 1)
    }
    const added: HeadConfig[] = []
    for (const [key, content] of Object.entries(override)) {
      const attr = key.startsWith('twitter:') ? 'name' : 'property'
      added.push(['meta', { [attr]: key, content }])
    }
    // Explicit canonical so the clean URL is the one search engines consolidate to.
    added.push(['link', { rel: 'canonical', href: url }])

    let structuredData: object | undefined
    if (rel === 'index.md') {
      structuredData = {
        '@context': 'https://schema.org',
        '@graph': [
          { ...ORGANIZATION, logo: `${SITE}/avatar.png`, sameAs: ['https://github.com/sema-lisp'] },
          { '@type': 'WebSite', '@id': `${SITE}/#website`, name: 'Sema', url: `${SITE}/`, publisher: { '@id': ORGANIZATION['@id'] } },
          {
            '@type': 'SoftwareApplication',
            name: 'Sema',
            url: `${SITE}/`,
            description,
            applicationCategory: 'DeveloperApplication',
            operatingSystem: 'macOS, Linux, Windows',
            ...(SEMA_VERSION && { softwareVersion: SEMA_VERSION }),
            license: 'https://opensource.org/license/mit',
            downloadUrl: 'https://github.com/sema-lisp/sema/releases/latest',
            offers: { '@type': 'Offer', price: '0', priceCurrency: 'USD' },
            publisher: { '@id': ORGANIZATION['@id'] },
          },
        ],
      }
    } else if (rel.startsWith('docs/')) {
      structuredData = {
        '@context': 'https://schema.org',
        '@type': 'TechArticle',
        headline: title,
        description,
        url,
        mainEntityOfPage: url,
        image: img,
        inLanguage: 'en',
        isPartOf: { '@type': 'WebSite', '@id': `${SITE}/#website`, name: 'Sema', url: `${SITE}/` },
        publisher: ORGANIZATION,
      }
    }
    if (structuredData) {
      added.push(['script', { type: 'application/ld+json' }, JSON.stringify(structuredData).replace(/</g, '\\u003c')])
    }
    return added
  },

  markdown: {
    languages: [semaLang as any],
    theme: { light: semaCodeTheme as any, dark: semaCodeTheme as any },
  },
})
