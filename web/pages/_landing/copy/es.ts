import type { LandingCopy } from "./en";

export const es: LandingCopy = {
  meta: {
    title: "Outer · Aloja las aplicaciones que crea tu agente de IA",
    description:
      "Describe la aplicación que necesitas. Claude, ChatGPT o Codex la crea con una base de datos, inicio de sesión y correo electrónico. Outer la aloja en un enlace que puedes compartir.",
    ogTitle: "Outer · Tu agente crea la aplicación. Outer la aloja.",
    ogImageAlt: "Outer. Tu agente crea la aplicación. Outer la aloja.",
    jsonLdDescription:
      "Outer aloja las aplicaciones que crea tu agente de IA, con una base de datos, inicio de sesión y correo electrónico, en un enlace que puedes compartir.",
  },
  skip: "Ir al contenido",
  header: {
    mainNav: "Navegación principal",
    elsewhere: "Outer en otras plataformas",
    ideas: "Ideas",
    how: "Cómo funciona",
    pricing: "Precios",
    docs: "Documentación",
    signIn: "Iniciar sesión",
    connect: "Conecta tu agente",
    github: "Outer en GitHub",
    discord: "Outer en Discord",
    x: "Outer en X",
  },
  switcher: {
    label: "Idioma",
    en: "English",
    pl: "Polski",
    es: "Español",
  },
  hero: {
    line1: "Tu agente crea la aplicación.",
    line2: "Outer la aloja.",
    lede: "Describe la aplicación que necesitas. Tu agente de IA la crea con una base de datos, inicio de sesión y correo electrónico, y te da un enlace para usarla.",
    addClaude: "Añadir a Claude",
    addChatGPT: "Añadir a ChatGPT",
    notePre: "¿Usas Codex u otro cliente MCP? Pega la dirección o sigue",
    noteLink: "los pasos de configuración",
    notePost: ". Para empezar gratis solo necesitas una dirección de correo electrónico.",
  },
  panel: {
    session: "Sesión del agente",
    live: "En funcionamiento",
    building: "Creando la aplicación",
    ask: "Crea una página de pedidos anticipados para Maple Street Bakery. Los pedidos se recogen el sábado, de 9 a 12. Envíame un correo con cada pedido.",
    whatDid: "Qué hizo el agente",
    buildLog: "Registro de creación",
    sampleRun: "Ejemplo de un minuto",
    replay: "Repetir",
    finishedApp: "Aplicación terminada: pedidos anticipados de Maple Street Bakery",
    bakeryName: "Maple Street Bakery",
    bakerySub: "Recogida el sábado, de 9 a 12",
    order: "Pedir",
    soldOut: "Agotado",
    steps: [
      {
        title: "Leyó la solicitud",
        log: "página de pedidos anticipados · turnos de recogida · correo con cada pedido",
        time: "0:03",
      },
      { title: "Creó la aplicación", log: "maple-street-bakery · 14 archivos", time: "0:12" },
      {
        title: "Añadió una base de datos y el inicio de sesión",
        log: "tablas: loaves, slots, orders",
        time: "0:27",
      },
      {
        title: "Comprobó la aplicación",
        log: "comprobación superada · la captura se ve bien",
        time: "0:45",
      },
      { title: "Publicó la aplicación", log: "maple-street-bakery.outer.now · 200", time: "0:58" },
    ],
    loaves: [
      { name: "Pan rústico de masa madre", price: "$9", left: "Quedan 12" },
      { name: "Pan de centeno con semillas", price: "$10", left: "Quedan 5" },
      { name: "Bollos dulces, 4 unidades", price: "$12", left: null },
    ],
  },
  ideas: {
    title: "Cada una de estas aplicaciones empezó con una frase.",
    lede: "Las personas inician sesión, los pedidos se guardan y los recordatorios se envían automáticamente. Debajo de cada frase puedes ver la aplicación que se creó a partir de ella.",
    filterLabel: "Filtrar ideas según a quién van dirigidas",
    all: "Todos",
    filters: ["Todos", "Hogar", "Trabajo", "Comunidad", "Negocios"],
    openLiveApp: ", abrir la aplicación",
    soldOut: "Agotado",
    demos: [
      {
        id: "chores",
        name: "Tabla de tareas del hogar",
        slug: "okafor-chores",
        tone: "t-sun",
        category: "Hogar",
        prompt:
          "Crea una tabla de tareas para nuestra familia en la que los niños ganen estrellas cada semana.",
      },
      {
        id: "bakery",
        name: "Maple Street Bakery",
        slug: "maple-street-bakery",
        tone: "t-clay",
        category: "Negocios",
        prompt:
          "Quiero recibir pedidos anticipados del pan de masa madre que horneamos el sábado en nuestra panadería.",
      },
      {
        id: "signup",
        name: "Yoga del sábado",
        slug: "saturday-yoga",
        tone: "t-sage",
        category: "Comunidad",
        prompt:
          "Crea una página de inscripción para mi clase de yoga del sábado, con 20 plazas y lista de espera.",
      },
      {
        id: "standup",
        name: "Seguimiento diario",
        slug: "fieldnotes-standup",
        tone: "t-slate",
        category: "Trabajo",
        prompt:
          "Crea un tablero donde cada persona del equipo publique qué hizo ayer y qué hará después.",
      },
      {
        id: "rsvp",
        name: "Elena & Sam",
        slug: "elena-and-sam",
        tone: "t-rose",
        category: "Hogar",
        prompt:
          "Crea una página para que los invitados confirmen si asistirán a nuestra boda y elijan su menú.",
      },
      {
        id: "bookclub",
        name: "Chapter & Verse",
        slug: "chapter-and-verse",
        tone: "t-plum",
        category: "Comunidad",
        prompt:
          "Quiero llevar un registro de lo que lee nuestro club de lectura y de quién ya terminó cada libro.",
      },
    ],
    choresCaption: "Semana del 24 de noviembre",
    choresRows: [
      { name: "Maya", task: "Ordenar la habitación", stars: 4 },
      { name: "Leo", task: "Lavar los platos", stars: 3 },
      { name: "Noah", task: "Pasear a Biscuit", stars: 5 },
    ],
    starsOf5: "{n} de 5 estrellas",
    bakeryCaption: "Recogida el sábado, de 9 a 12 · 17 pedidos",
    bakeryItems: [
      { name: "Pan rústico de masa madre", left: "Quedan 12" },
      { name: "Pan de centeno con semillas", left: "Quedan 5" },
      { name: "Bollos dulces, 4 unidades", left: "Agotado" },
    ],
    signupCaption: "Sábado a las 9:00 · Sala B",
    signupBig: "14",
    signupTotal: "/20",
    signupMeter: "14 de 20 plazas ocupadas",
    signupFoot: "Priya, Tom, Ana, Jo y 10 personas más",
    standupCaption: "Lunes · 6 de 7 personas han publicado",
    standupPosts: [
      {
        who: "Ines",
        text: "Ya está disponible la exportación de facturas. Hoy trabajaré en los recordatorios.",
      },
      { who: "Dev", text: "Necesito que Ana me envíe el archivo del logo para poder seguir." },
    ],
    rsvpCaption: "13 de junio · Han respondido 64 de 80 personas",
    rsvpYes: "Asistiré con gusto",
    rsvpNo: "Lamento no poder asistir",
    rsvpMeals: ["Pollo", "Pescado", "Menú vegetariano"],
    bookCaption: "Próxima reunión el 12 de diciembre",
    bookBooks: [
      { title: "The Berry Pickers", note: "Las 8 personas lo terminaron" },
      { title: "James", note: "5 de 8 personas" },
    ],
  },
  mcp: {
    label: "Dirección a la que se conecta tu agente",
    copy: "Copiar",
    copied: "Copiado",
  },
  starter: {
    title: "¿No sabes qué aplicación crear?",
    lede: "Conecta Outer y pega este mensaje en el chat con tu agente. El agente leerá la guía de Outer, te hará unas preguntas y te sugerirá aplicaciones que se adapten a tus necesidades.",
    prompt: `Vamos a crear una aplicación en Outer. Primero, lee la guía de inicio rápido de Outer (herramienta docs, tema "quickstart").

Si todavía no te he dicho qué quiero, ayúdame a decidirlo. Hazme preguntas breves, de una en una: quién usará la aplicación, qué necesita hacer y si tendrá que iniciar sesión o recibir correos. Luego propón dos o tres aplicaciones sencillas que encajen y deja que elija.

Mantén sencilla la primera versión. Confirma conmigo la dirección de la aplicación, créala y envíame el enlace para abrirla. Después, pregúntame qué quiero cambiar.`,
    note: "Funciona con Claude, ChatGPT, Codex y cualquier agente conectado",
    copy: "Copiar mensaje",
    copied: "Copiado",
  },
  how: {
    title: "Cómo funciona",
    step1Title: "Conecta tu agente",
    step1Pre: "Añade Outer desde el",
    step1LinkClaude: "directorio de Claude",
    step1Mid: "o los",
    step1LinkChatGPT: "plugins de ChatGPT",
    step1Post:
      ", o pega la dirección en Codex o cualquier cliente MCP. Solo tienes que iniciar sesión una vez con tu correo electrónico.",
    step2Title: "Di qué necesitas",
    step2Body:
      "Descríbelo con tus propias palabras. El agente te pide los detalles que necesita y luego crea la aplicación.",
    step2You: "Y avísame por correo cuando se libere una plaza.",
    step2Agent: "Listo. Ya están activadas la lista de espera y las notificaciones por correo.",
    step3Title: "Comparte el enlace",
    step3Body:
      "La aplicación ya está disponible en su propia dirección. Envía el enlace a tu familia, a tu equipo o a tus clientes.",
    step3Link: "saturday-yoga.outer.now",
  },
  included: {
    title: "Qué incluye cada aplicación",
    lede: "Una página muestra texto. Estas aplicaciones guardan los datos de las personas que las usan, les envían mensajes y siguen funcionando mientras duermes.",
    items: [
      [
        "Almacenamiento de datos",
        "Las inscripciones, los pedidos y las respuestas se guardan en la base de datos de la aplicación.",
      ],
      [
        "Inicio de sesión",
        "Cada miembro tiene su propia cuenta y la aplicación puede identificarlo.",
      ],
      ["Carga de archivos", "Las fotos y los documentos se guardan con la aplicación."],
      ["Correo electrónico", "Las confirmaciones y los recordatorios se envían automáticamente."],
      [
        "Tareas programadas",
        "Los resúmenes matutinos y los recordatorios semanales se envían automáticamente.",
      ],
      [
        "Actualizaciones en tiempo real",
        "Quienes tienen abierta la página ven los cambios en cuanto ocurren.",
      ],
      [
        "Copias de seguridad",
        "Cada noche se crea una copia que puedes restaurar. Pro conserva las de los últimos 30 días.",
      ],
      [
        "Visitas y errores",
        "Recuento de visitas e informes de errores sin scripts de seguimiento.",
      ],
      ["Reversión de cambios", "Puedes revertir cualquier publicación en un solo paso."],
      ["Tu propia dirección", "Usa tu dominio con Pro o conserva name.outer.now."],
    ],
  },
  pricing: {
    title: "Empieza gratis y cambia de plan cuando lo necesites.",
    lede: "El plan gratuito incluye dos aplicaciones. Pro cuesta $8 al mes. Quienes se registren al inicio pagan $4 al mes mientras dure el descuento de lanzamiento.",
    caption: "Comparación del plan gratuito y Pro",
    free: "Gratis",
    freePrice: "$0",
    pro: "Pro",
    proPrice: "$8",
    perMonth: "/mes",
    proNote: "$4 para quienes se registren al inicio",
    rows: [
      ["Aplicaciones", "2", "20"],
      [
        "Quién puede acceder",
        "Cualquiera que tenga el enlace",
        "Acceso público, con posibilidad de aparecer en buscadores",
      ],
      ["En reposo", "Entra en reposo a los 15 minutos", "Sigue activa"],
      ["Distintivo de outer.now", "Distintivo pequeño", "Ninguno"],
      ["Base de datos y archivos", "100 MB y 250 MB", "5 GB y 25 GB"],
      [
        "Copias de seguridad",
        "Una cada noche, se guardan las últimas 3",
        "Una cada noche, se guardan las últimas 30 y puedes restaurar cualquiera",
      ],
      ["Registros", "24 horas", "30 días"],
      ["Dominio propio", "No", "Sí"],
      ["PIN o contraseña para visitantes", "No", "Sí"],
      ["Colaboradores", "No", "Hasta 10 por aplicación"],
      ["Vistas previas para probar cambios", "No", "Sí"],
    ],
    startFree: "Empieza gratis",
    goPro: "Cambia a Pro",
    morePre: "Puedes consultar todos los límites en la",
    moreLink: "página de planes",
    morePost: ".",
  },
  faq: {
    title: "Preguntas frecuentes",
    ledePre: "Si tienes otras preguntas, consulta la",
    ledeLink: "documentación",
    ledePost: ".",
    items: [
      [
        "¿Necesito saber programar?",
        "No. Describe la aplicación con tus propias palabras. Tu agente escribe el código y Outer aloja la aplicación. El código es tuyo y puedes consultarlo o exportarlo.",
      ],
      [
        "¿Qué agentes de IA funcionan con Outer?",
        "Claude, ChatGPT, Codex y cualquier otro cliente compatible con MCP. Solo tienes que añadir Outer una vez e iniciar sesión con tu correo electrónico.",
      ],
      [
        "¿Qué incluye el plan gratuito?",
        "Dos aplicaciones con base de datos, almacenamiento de archivos, inicio de sesión, correo electrónico y copias de seguridad cada noche. Cada aplicación entra en reposo tras 15 minutos sin visitas y se reactiva con la siguiente visita.",
      ],
      [
        "¿Puedo usar mi propio dominio?",
        "Sí, con Pro. Cada aplicación también recibe una dirección propia en outer.now, como saturday-yoga.outer.now.",
      ],
      [
        "¿Aparecerá mi aplicación en los buscadores?",
        "En el plan gratuito, cualquiera que tenga el enlace puede acceder y se pide a los buscadores que no indexen la aplicación. Con Pro, las aplicaciones pueden ser públicas y aparecer en los resultados de búsqueda.",
      ],
      [
        "¿Qué pasa con mis aplicaciones si dejo de usar Outer?",
        "Puedes exportar el código cuando quieras. Si eliminas tu cuenta, se borran tus aplicaciones y sus datos y se cancela el cobro de Pro.",
      ],
    ],
  },
  closing: {
    line1: "Describe tu aplicación esta noche.",
    line2: "Comparte el enlace mañana.",
    connect: "Conecta tu agente",
    facts: [
      "El código es tuyo. Expórtalo cuando quieras.",
      "Cada versión se comprueba antes de que los visitantes puedan verla.",
      "Puedes deshacer cualquier cambio en un solo paso.",
      "Las aplicaciones se mantienen fuera de los listados hasta que compartes el enlace.",
    ],
  },
  footer: {
    navAria: "Pie de página",
    docs: "Documentación",
    changelog: "Registro de cambios",
    console: "Console",
    terms: "Condiciones",
    privacyHref: "/privacy",
    privacy: "Privacidad",
    rights: "© 2026 Ryuz Corp",
  },
};
