// Refuses a malformed previews-list query the way the route does, so a stub answers 400 like the server.

const refuseMalformedPreviewsQuery = (route) => {
  const refuse = (message) => {
    route.fulfill({ status: 400, json: { code: "bad_request", message } });
    return true;
  };
  const url = new URL(route.request().url());
  if (url.pathname !== "/corvette/api/v1/previews") {
    route.fulfill({ status: 404, json: { code: "not_found", message: "no such route" } });
    return true;
  }
  const query = url.search.slice(1);
  const params = new Map();
  if (query !== "") {
    for (const segment of query.split("&")) {
      if (segment === "") {
        return refuse("empty query parameter");
      }
      const equals = segment.indexOf("=");
      if (equals === -1) {
        return refuse(`query parameter \`${decodeURIComponent(segment)}\` is missing its value`);
      }
      const name = decodeURIComponent(segment.slice(0, equals));
      if (!["camera", "start", "end"].includes(name)) {
        return refuse(`unknown query parameter \`${name}\``);
      }
      if (params.has(name)) {
        return refuse(`repeated query parameter \`${name}\``);
      }
      params.set(name, decodeURIComponent(segment.slice(equals + 1)));
    }
  }
  for (const name of ["camera", "start", "end"]) {
    if (!params.has(name)) {
      return refuse(`missing query parameter \`${name}\``);
    }
  }
  if (params.get("camera") === "") {
    return refuse("`camera` must name one camera");
  }
  const values = [];
  for (const name of ["start", "end"]) {
    if (!/^[+-]?(\d+(\.\d*)?|\.\d+)([eE][+-]?\d+)?$/.test(params.get(name))) {
      return refuse(`\`${name}\` must be a finite number of seconds, at least 0`);
    }
    const value = Number(params.get(name));
    if (!Number.isFinite(value) || value < 0) {
      return refuse(`\`${name}\` must be a finite number of seconds, at least 0`);
    }
    values.push(value);
  }
  const [start, end] = values;
  if (end < start) {
    return refuse("`end` must not be earlier than `start`");
  }
  if (end - start > 2678400) {
    return refuse("`end` is more than 2678400 seconds after `start`");
  }
  return false;
};

module.exports = { refuseMalformedPreviewsQuery };
