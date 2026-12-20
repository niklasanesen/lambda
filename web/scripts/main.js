const apiUrl =
  location.hostname === "lambda.new"
    ? "https://api.lambda.new"
    : "http://127.0.0.1:8080";

document.body.addEventListener("htmx:config:request", function (e) {
  e.detail.ctx.request.action = apiUrl + e.detail.ctx.request.action;
  e.detail.ctx.request.credentials = "include";
});
