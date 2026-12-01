const HTML: &str = "text/html; charset=utf-8";
const CSS: &str = "text/css; charset=utf-8";
const SCRIPT: &str = "text/javascript; charset=utf-8";

pub const INDEX: &str = include_str!("../ui/index.html");
pub const FILES: &[(&str, &str, &str)] = &[
    ("/", HTML, INDEX),
    ("/style.css", CSS, include_str!("../ui/style.css")),
    ("/app.js", SCRIPT, include_str!("../ui/app.js")),
    ("/client.js", SCRIPT, include_str!("../ui/client.js")),
    ("/i18n.js", SCRIPT, include_str!("../ui/i18n.js")),
    ("/filters.js", SCRIPT, include_str!("../ui/filters.js")),
    ("/params.js", SCRIPT, include_str!("../ui/params.js")),
    ("/suggest.js", SCRIPT, include_str!("../ui/suggest.js")),
    ("/curl.js", SCRIPT, include_str!("../ui/curl.js")),
    ("/qr.js", SCRIPT, include_str!("../ui/qr.js")),
    ("/mobile.js", SCRIPT, include_str!("../ui/mobile.js")),
];
