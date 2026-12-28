// Runs in the page's own world, because the widget's callback lives there.
// Without a token it only reports how one would be handed over.
(kind, token) => {
  const NAMES = {
    cloudflare_turnstile: "cf-turnstile-response",
    hcaptcha: "h-captcha-response",
    recaptcha: "g-recaptcha-response",
  };
  const name = NAMES[kind];
  const widget = document.querySelector(
    { cloudflare_turnstile: ".cf-turnstile", hcaptcha: ".h-captcha", recaptcha: ".g-recaptcha" }[kind],
  );
  const fields = [...document.querySelectorAll(`[name="${name}"]`)];
  const form = fields.find((f) => f.form)?.form || widget?.closest("form");
  const path = widget?.getAttribute("data-callback");
  const callback = path && path.split(".").reduce((o, key) => o?.[key], window);
  // Never send a form that a human still has to fill in, such as a login.
  const complete =
    form &&
    ![...form.elements].some(
      (e) => e.name !== name && (/^(textarea|select)$/.test(e.localName) ||
        (e.localName === "input" && !/^(hidden|submit|button|image|reset)$/.test(e.type))),
    );
  const how =
    typeof callback === "function" ? "callback" : complete ? "submit" : form || fields.length ? "fill" : null;
  if (!token || !how) return how;

  if (form && !fields.some((f) => f.form === form)) {
    const field = document.createElement("input");
    field.type = "hidden";
    field.name = name;
    form.append(field);
    fields.push(field);
  }
  for (const field of fields) field.value = token;
  if (how === "callback") callback(token);
  if (how === "submit") form.requestSubmit();
  return how;
}
