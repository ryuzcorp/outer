// Landing copy. en.ts is the source of truth: `LandingCopy` pins every
// key, so a missing key in pl.ts or es.ts fails typecheck (and the build).
// Product names, URLs, code, slugs and demo app names stay in English in
// every locale; everything else is translated.

export interface StepCopy {
  title: string;
  log: string;
  time: string;
}

export interface LoafCopy {
  name: string;
  price: string;
  left: string | null;
}

export interface DemoRowCopy {
  name: string;
  task: string;
  stars: number;
}

export interface DemoItemCopy {
  name: string;
  left: string;
}

export interface DemoPostCopy {
  who: string;
  text: string;
}

export interface DemoBookCopy {
  title: string;
  note: string;
}

export interface DemoCopy {
  id: string;
  name: string;
  slug: string;
  tone: string;
  category: string;
  prompt: string;
}

export interface LandingCopy {
  meta: {
    title: string;
    description: string;
    ogTitle: string;
    ogImageAlt: string;
    jsonLdDescription: string;
  };
  skip: string;
  header: {
    mainNav: string;
    elsewhere: string;
    ideas: string;
    how: string;
    pricing: string;
    docs: string;
    signIn: string;
    connect: string;
    github: string;
    discord: string;
    x: string;
  };
  switcher: {
    label: string;
    /** The footer's copy of the language links; distinct from `label` so the
     * two navigation landmarks have different names. */
    footerLabel: string;
    en: string;
    pl: string;
    es: string;
  };
  hero: {
    line1: string;
    line2: string;
    lede: string;
    addClaude: string;
    notePre: string;
    noteLink: string;
    notePost: string;
  };
  panel: {
    session: string;
    live: string;
    building: string;
    ask: string;
    whatDid: string;
    buildLog: string;
    sampleRun: string;
    replay: string;
    finishedApp: string;
     bakeryName: string;
     bakerySub: string;
     order: string;
     soldOut: string;
     steps: StepCopy[];
     loaves: LoafCopy[];
  };
  ideas: {
    title: string;
    lede: string;
    filterLabel: string;
    all: string;
    filters: string[];
    openLiveApp: string;
    soldOut: string;
    demos: DemoCopy[];
    choresCaption: string;
    choresRows: DemoRowCopy[];
    starsOf5: string;
    bakeryCaption: string;
    bakeryItems: DemoItemCopy[];
    signupCaption: string;
    signupBig: string;
    signupTotal: string;
    signupMeter: string;
    signupFoot: string;
    standupCaption: string;
    standupPosts: DemoPostCopy[];
    rsvpCaption: string;
    rsvpYes: string;
    rsvpNo: string;
    rsvpMeals: string[];
    bookCaption: string;
    bookBooks: DemoBookCopy[];
  };
  mcp: {
    label: string;
    copy: string;
    copied: string;
  };
  starter: {
    title: string;
    lede: string;
    prompt: string;
    note: string;
    copy: string;
    copied: string;
  };
  how: {
    title: string;
    step1Title: string;
    step1Pre: string;
    step1Link: string;
    step1Post: string;
    step2Title: string;
    step2Body: string;
    step2You: string;
    step2Agent: string;
    step3Title: string;
    step3Body: string;
    step3Link: string;
  };
  included: {
    title: string;
    lede: string;
    items: [string, string][];
  };
  pricing: {
    title: string;
    lede: string;
    caption: string;
    free: string;
    freePrice: string;
    pro: string;
    proPrice: string;
    perMonth: string;
    proNote: string;
    rows: [string, string, string][];
    startFree: string;
    goPro: string;
    morePre: string;
    moreLink: string;
    morePost: string;
  };
  faq: {
    title: string;
    ledePre: string;
    ledeLink: string;
    ledePost: string;
    items: [string, string][];
  };
  closing: {
    line1: string;
    line2: string;
    connect: string;
    facts: string[];
  };
  footer: {
    navAria: string;
    docs: string;
    changelog: string;
    console: string;
    terms: string;
    privacy: string;
    privacyHref: string;
    rights: string;
  };
}

export const en: LandingCopy = {
  meta: {
    title: "Outer · Host the apps your AI agent builds",
    description:
      "Describe the app you need. Claude, ChatGPT or Codex builds it with a database, sign-in and email, and Outer runs it at a link you can share.",
    ogTitle: "Outer · Your agent builds it. Outer runs it.",
    ogImageAlt: "Outer. Your agent builds it. Outer runs it.",
    jsonLdDescription:
      "Outer hosts the apps your AI agent builds, with a database, sign-in and email, at a link you can share.",
  },
  skip: "Skip to content",
  header: {
    mainNav: "Main",
    elsewhere: "Outer elsewhere",
    ideas: "Ideas",
    how: "How it works",
    pricing: "Pricing",
    docs: "Docs",
    signIn: "Sign in",
    connect: "Connect your agent",
    github: "Outer on GitHub",
    discord: "Outer on Discord",
    x: "Outer on X",
  },
  switcher: {
    label: "Language",
    footerLabel: "Choose a language",
    en: "English",
    pl: "Polski",
    es: "Español",
  },
  hero: {
    line1: "Your agent builds it.",
    line2: "Outer runs it.",
    lede: "Describe the app you need. Your AI agent builds it with a database, sign‑in and email, and hands you a link that works.",
    addClaude: "Add to Claude",
    notePre: "ChatGPT, Codex or another MCP client? Paste the address, or follow",
    noteLink: "the setup steps",
    notePost: ". Free to start with an email address.",
  },
  panel: {
    session: "Agent session",
    live: "Live",
    building: "Building",
    ask: "Make a pre-order page for Maple Street Bakery. Saturday pickup, 9 to 12. Email me each order.",
    whatDid: "What the agent did",
    buildLog: "Build log",
    sampleRun: "Sample run, about a minute",
    replay: "Replay",
    finishedApp: "The finished app: Maple Street Bakery pre-orders",
    bakeryName: "Maple Street Bakery",
    bakerySub: "Saturday pickup, 9 to 12",
    order: "Order",
    soldOut: "Sold out",
    steps: [
      {
        title: "Read the request",
        log: "pre-order page · pickup slots · order email",
        time: "0:03",
      },
      { title: "Created the app", log: "maple-street-bakery · 14 files", time: "0:12" },
      { title: "Added a database and sign-in", log: "tables: loaves, slots, orders", time: "0:27" },
      { title: "Checked the build", log: "check passed · screenshot looks right", time: "0:45" },
      { title: "Deployed", log: "maple-street-bakery.outer.now · 200", time: "0:58" },
    ],
    loaves: [
      { name: "Country sourdough", price: "$9", left: "12 left" },
      { name: "Seeded rye", price: "$10", left: "5 left" },
      { name: "Morning buns, 4", price: "$12", left: null },
    ],
  },
  ideas: {
    title: "Every one of these started as one sentence.",
    lede: "People sign in, orders get saved, reminders go out. Below each sentence is the app it turned into.",
    filterLabel: "Filter ideas by who they're for",
    all: "All",
    filters: ["All", "Home", "Work", "Community", "Business"],
    openLiveApp: ", open the live app",
    soldOut: "Sold out",
    demos: [
      {
        id: "chores",
        name: "Chore chart",
        slug: "okafor-chores",
        tone: "t-sun",
        category: "Home",
        prompt: "Make a chore chart for our family where the kids earn stars each week.",
      },
      {
        id: "bakery",
        name: "Maple Street Bakery",
        slug: "maple-street-bakery",
        tone: "t-clay",
        category: "Business",
        prompt: "Take pre-orders for our bakery's Saturday sourdough run.",
      },
      {
        id: "signup",
        name: "Saturday yoga",
        slug: "saturday-yoga",
        tone: "t-sage",
        category: "Community",
        prompt: "A sign-up sheet for my Saturday yoga class with 20 spots and a waitlist.",
      },
      {
        id: "standup",
        name: "Standup",
        slug: "fieldnotes-standup",
        tone: "t-slate",
        category: "Work",
        prompt: "A board where our team posts what they did yesterday and what's next.",
      },
      {
        id: "rsvp",
        name: "Elena & Sam",
        slug: "elena-and-sam",
        tone: "t-rose",
        category: "Home",
        prompt: "An RSVP page for our wedding with meal choices.",
      },
      {
        id: "bookclub",
        name: "Chapter & Verse",
        slug: "chapter-and-verse",
        tone: "t-plum",
        category: "Community",
        prompt: "Track what our book club is reading and who has finished.",
      },
    ],
    choresCaption: "Week of Nov 24",
    choresRows: [
      { name: "Maya", task: "Tidy room", stars: 4 },
      { name: "Leo", task: "Dishes", stars: 3 },
      { name: "Noah", task: "Walk Biscuit", stars: 5 },
    ],
    starsOf5: "{n} of 5 stars",
    bakeryCaption: "Pickup Saturday, 9 to 12 · 17 orders",
    bakeryItems: [
      { name: "Country sourdough", left: "12 left" },
      { name: "Seeded rye", left: "5 left" },
      { name: "Morning buns, 4", left: "Sold out" },
    ],
    signupCaption: "Saturday 9:00 · Hall B",
    signupBig: "14",
    signupTotal: "/20",
    signupMeter: "14 of 20 spots taken",
    signupFoot: "Priya, Tom, Ana, Jo and 10 more",
    standupCaption: "Monday · 6 of 7 posted",
    standupPosts: [
      { who: "Ines", text: "Shipped the invoice export. Today: reminders." },
      { who: "Dev", text: "Blocked on the logo file from Ana." },
    ],
    rsvpCaption: "June 13 · 64 of 80 replied",
    rsvpYes: "Joyfully accepts",
    rsvpNo: "Regretfully declines",
    rsvpMeals: ["Chicken", "Fish", "Vegetarian"],
    bookCaption: "Next meeting Dec 12",
    bookBooks: [
      { title: "The Berry Pickers", note: "all 8 finished" },
      { title: "James", note: "5 of 8" },
    ],
  },
  mcp: {
    label: "The address your agent connects to",
    copy: "Copy",
    copied: "Copied",
  },
  starter: {
    title: "Not sure what to build?",
    lede: "Connect Outer, then paste this into your agent. It reads Outer's guide, asks you a few questions and suggests apps that fit.",
    prompt: `Let's build an app on Outer. First, read Outer's quickstart (docs tool, topic "quickstart").

If I haven't told you what I want, help me find it. Ask me short questions, one at a time: who it's for, what they need to get done, and whether people sign in or get emails. Then suggest two or three small apps that fit and let me pick.

Keep the first version small. Confirm the app's address with me, build it, and send me the live link. Then ask what to change next.`,
    note: "Works in Claude, ChatGPT, Codex and any connected agent",
    copy: "Copy prompt",
    copied: "Copied",
  },
  how: {
    title: "How it works",
    step1Title: "Connect your agent",
    step1Pre: "Add Outer from the",
    step1Link: "Claude directory",
    step1Post:
      ", or paste the address into ChatGPT, Codex or any MCP client. You sign in once with your email.",
    step2Title: "Say what you want",
    step2Body: "Plain words are enough. The agent asks what it needs to know, then builds.",
    step2You: "And email me when a spot opens up.",
    step2Agent: "Done. Waitlist and email alerts are in.",
    step3Title: "Share the link",
    step3Body:
      "The app is live at its own address. Send it to the family, the team or your customers.",
    step3Link: "saturday-yoga.outer.now",
  },
  included: {
    title: "What every app gets",
    lede: "A page shows words. These apps remember people, send them things and keep working while you sleep.",
    items: [
      ["Saved data", "Sign-ups, orders and replies go into the app's own database."],
      ["Sign-in", "Members get accounts, so the app knows who is who."],
      ["File uploads", "Photos and documents, stored with the app."],
      ["Email", "Confirmations and reminders go out on their own."],
      ["Schedules", "Morning digests and weekly reminders run without you."],
      ["Live updates", "Everyone looking at the page sees changes as they happen."],
      ["Backups", "Every night, with restore. Pro keeps 30 days."],
      ["Visitors and errors", "Counts and error reports, no tracking script."],
      ["Undo", "Any deploy rolls back in one step."],
      ["Your own address", "Use your domain on Pro, or keep name.outer.now."],
    ],
  },
  pricing: {
    title: "Start free. Upgrade when it matters.",
    lede: "Free covers two apps. Pro is $8 a month. Early users pay $4 a month while the launch discount runs.",
    caption: "Free and Pro compared",
    free: "Free",
    freePrice: "$0",
    pro: "Pro",
    proPrice: "$8",
    perMonth: "/month",
    proNote: "$4 for early users",
    rows: [
      ["Apps", "2", "20"],
      ["Who can visit", "Anyone with the link", "Public, and search engines can list it"],
      ["When idle", "Sleeps after 15 minutes", "Stays warm"],
      ["outer.now badge", "Small badge", "None"],
      ["Database and files", "100 MB and 250 MB", "5 GB and 25 GB"],
      ["Backups", "Nightly, last 3 kept", "Nightly, last 30 kept, restore any day"],
      ["Logs", "24 hours", "30 days"],
      ["Custom domain", "No", "Yes"],
      ["PIN or password for visitors", "No", "Yes"],
      ["Collaborators", "No", "Up to 10 per app"],
      ["Try changes on a preview copy", "No", "Yes"],
    ],
    startFree: "Start free",
    goPro: "Go Pro",
    morePre: "Every limit is on the",
    moreLink: "plans page",
    morePost: ".",
  },
  faq: {
    title: "Questions",
    ledePre: "Anything not covered here is in the",
    ledeLink: "docs",
    ledePost: ".",
    items: [
      [
        "Do I need to know how to code?",
        "No. You describe the app in plain words, your agent writes the code, and Outer runs it. The code stays yours to read or export.",
      ],
      [
        "Which AI agents work with Outer?",
        "Claude, ChatGPT, Codex and any other client that supports MCP. You add Outer once and sign in with your email.",
      ],
      [
        "What does the free plan include?",
        "Two apps with a database, file storage, sign-in, email and nightly backups. A free app sleeps after 15 minutes without visitors and wakes on the next visit.",
      ],
      [
        "Can I use my own domain?",
        "On Pro, yes. Every app also gets its own address on outer.now, like saturday-yoga.outer.now.",
      ],
      [
        "Will search engines list my app?",
        "Not on Free. Anyone with the link can visit, but search engines are asked to skip it. Pro apps can be public and listed.",
      ],
      [
        "What happens to my apps if I leave?",
        "Export the code whenever you like. Deleting your account removes your apps and their data, and cancels Pro billing.",
      ],
    ],
  },
  closing: {
    line1: "Describe it tonight.",
    line2: "Share the link tomorrow.",
    connect: "Connect your agent",
    facts: [
      "Your code is yours. Export it whenever you like.",
      "Every deploy is checked before anyone sees it.",
      "Any change can be undone in one step.",
      "Apps stay unlisted until you share the link.",
    ],
  },
  footer: {
    navAria: "Footer",
    docs: "Docs",
    changelog: "Changelog",
    console: "Console",
    terms: "Terms",
    privacyHref: "/privacy",
    privacy: "Privacy",
    rights: "© 2026 Ryuz Corp",
  },
};
