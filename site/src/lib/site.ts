import { languages, paths, translatePath, type Language } from "./i18n.ts";
export * from "./i18n.ts";
export const origin = "https://koi.hypolabs.co";
export const repo = "https://github.com/getkoi/koi";
export const author = "Matheus P. Silva";
// The Author tab and every byline lead to the author's own site.
export const authorSite = "https://matheusps.com";
export const github = "https://github.com/matheusps";
export const sponsors = "https://github.com/sponsors/matheusps";
export const linkedin =
  "https://www.linkedin.com/in/matheus-proc%C3%B3pio-da-silva-898088a6/";
export const words = {
  pt: {
    home: "Início",
    docs: "Documentação",
    guide: "Primeiros passos",
    guides: "Guias",
    stories: "Histórias",
    author: "Autor",
    recipes: "Receitas de sensores",
    sandboxRecipes: "Receitas de sandbox",
    pricing: "Preço",
    menu: "Menu",
    skip: "Pular para o conteúdo",
    copy: "Copiar",
    copied: "Copiado",
    copyFail: "Selecione o texto e copie manualmente.",
    read: "Ler a história",
    language: "Idioma",
  },
  en: {
    home: "Home",
    docs: "Documentation",
    guide: "Getting started",
    guides: "Guides",
    stories: "Stories",
    author: "Author",
    recipes: "Sensor recipes",
    sandboxRecipes: "Sandbox recipes",
    pricing: "Pricing",
    menu: "Menu",
    skip: "Skip to content",
    copy: "Copy",
    copied: "Copied",
    copyFail: "Select the text and copy it manually.",
    read: "Read the story",
    language: "Language",
  },
};
export const intro = {
  pt: "Pare de vigiar seus agentes de código. Você combina o plano e como provar que funciona. O Koi executa fase por fase, confere cada resultado no repositório e só para quando a decisão é sua ou quando a entrega está pronta para você testar.",
  en: "Stop babysitting your coding agents. Agree on the plan and how to prove it works. Koi runs it phase by phase, checks every result in your repository, and stops only when the call is yours or the work is ready for you to try.",
};
export const prompt = {
  pt: `Use o Junji neste repositório. Quero resolver [problema]. O resultado que espero é [o que deve mudar].

Confira se há trabalho em andamento em .koi/run/. Se houver, mostre em que ponto está e aguarde. Se for um trabalho novo, prepare um plano em fases, com as verificações que provam que cada fase funciona.

Espere minha aprovação. Depois execute a primeira fase, rode as verificações combinadas e faça o commit. Pare aí para eu conferir o resultado antes de deixar o resto rodar.`,
  en: `Use Junji in this repository. I want to solve [problem]. The outcome I want is [what should change].

Check .koi/run/ for work in progress. If you find any, show me where it stands and wait. For new work, prepare a plan in phases, with the checks that prove each phase works.

Wait for my approval. Then run the first phase, run the agreed checks, and commit. Stop there so I can check the result before the rest runs on its own.`,
};
// The share card every page uses: the landing art at 1200×630, the size
// link previews expect, as JPEG because some of them skip WebP.
export const shareImage = {
  url: origin + "/art/share.jpg",
  width: 1200,
  height: 630,
  alt: {
    pt: "Ilustração a nanquim de duas carpas koi nadando entre pedras.",
    en: "Ink illustration of two koi fish swimming past rocks.",
  },
};
export const published = {
  article: "2026-09-02",
  ways: "2026-12-03",
  sensors: "2026-12-07",
  hammer: "2026-12-09",
};
type JsonLd = Record<string, unknown>;
export type HeadExtras = {
  type?: "website" | "article";
  // Marks the page as an article by the site's author.
  published?: string;
  data?: JsonLd[];
};
// Keeps "</script>" inside a string from closing the tag.
const ldJson = (data: JsonLd) =>
  JSON.stringify({ "@context": "https://schema.org", ...data }).replace(
    /</g,
    "\\u003c",
  );
export function metadata(
  lang: Language,
  path: string,
  title: string,
  description: string,
  extras: HeadExtras = {},
) {
  const name = title + " · Koi",
    other = lang === "pt" ? "en" : "pt",
    ogLocale = { pt: "pt_BR", en: "en_US" };
  return {
    meta: [
      { title: name },
      { name: "description", content: description },
      { property: "og:type", content: extras.type ?? "website" },
      { property: "og:site_name", content: "Koi" },
      { property: "og:title", content: name },
      { property: "og:description", content: description },
      { property: "og:url", content: origin + path },
      { property: "og:image", content: shareImage.url },
      { property: "og:image:type", content: "image/jpeg" },
      { property: "og:image:width", content: String(shareImage.width) },
      { property: "og:image:height", content: String(shareImage.height) },
      { property: "og:image:alt", content: shareImage.alt[lang] },
      { property: "og:locale", content: ogLocale[lang] },
      { property: "og:locale:alternate", content: ogLocale[other] },
      ...(extras.published
        ? [
            { name: "author", content: author },
            { property: "article:published_time", content: extras.published },
            { property: "article:author", content: authorSite },
          ]
        : []),
      { name: "twitter:card", content: "summary_large_image" },
      { name: "twitter:title", content: name },
      { name: "twitter:description", content: description },
      { name: "twitter:image", content: shareImage.url },
      { name: "twitter:image:alt", content: shareImage.alt[lang] },
    ],
    links: [
      { rel: "canonical", href: origin + path },
      ...(["pt", "en"] as const).map((l) => ({
        rel: "alternate",
        hrefLang: languages[l],
        href: origin + translatePath(path, l),
      })),
      // Portuguese is the site's default language, served at the root.
      {
        rel: "alternate",
        hrefLang: "x-default",
        href: origin + translatePath(path, "pt"),
      },
    ],
    scripts: (extras.data ?? []).map((data) => ({
      type: "application/ld+json",
      children: ldJson(data),
    })),
  };
}

// schema.org nodes for the structured data in page heads.
const organization = {
  "@type": "Organization",
  "@id": origin + "/#organization",
  name: "Koi",
  url: origin + "/",
  logo: origin + "/apple-touch-icon.png",
  sameAs: [repo],
};
export const structured = {
  site: (lang: Language): JsonLd[] => [
    {
      "@type": "WebSite",
      "@id": origin + "/#website",
      name: "Koi",
      alternateName: "koi.hypolabs.co",
      url: origin + "/",
      inLanguage: languages[lang],
      publisher: { "@id": origin + "/#organization" },
    },
    organization,
  ],
  software: (lang: Language, description: string): JsonLd => ({
    "@type": "SoftwareApplication",
    name: "Koi",
    url: origin + paths[lang].home,
    description,
    applicationCategory: "DeveloperApplication",
    operatingSystem: "macOS, Linux",
    license: "https://opensource.org/licenses/MIT",
    isAccessibleForFree: true,
    offers: { "@type": "Offer", price: "0", priceCurrency: "USD" },
    image: shareImage.url,
    sameAs: [repo],
    author: { "@type": "Person", name: author, url: github },
    publisher: { "@id": origin + "/#organization" },
  }),
  article: (
    lang: Language,
    path: string,
    headline: string,
    description: string,
    date: string,
  ): JsonLd => ({
    "@type": "Article",
    headline,
    description,
    url: origin + path,
    mainEntityOfPage: origin + path,
    inLanguage: languages[lang],
    datePublished: date,
    image: shareImage.url,
    author: {
      "@type": "Person",
      name: author,
      url: authorSite,
      sameAs: [github, linkedin],
    },
    publisher: { "@id": origin + "/#organization" },
  }),
  breadcrumbs: (items: [string, string][]): JsonLd => ({
    "@type": "BreadcrumbList",
    itemListElement: items.map(([name, path], i) => ({
      "@type": "ListItem",
      position: i + 1,
      name,
      item: origin + path,
    })),
  }),
};

export const storyTitle = "Harvest Engineering";
export const waysTitle = { pt: "Os caminhos do Koi", en: "The Paths of Koi" };
export const hammerTitle = {
  pt: "O Koi não é o martelo para todos os seus pregos",
  en: "Koi Is Not the Hammer for All Your Nails",
};
export const sensorsTitle = {
  pt: "Guias antes, sensores depois",
  en: "Guides before, sensors after",
};
