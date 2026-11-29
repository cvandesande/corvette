// Refuses a malformed /corvette/api/v1/recordings query the way the route does, so a stub answers 400 like the server.

const refuseMalformedRecordingsQuery = (route) => {
  const refuse = (message) => {
    route.fulfill({ status: 400, json: { code: "bad_request", message } });
    return true;
  };
  const url = route.request().url();
  const query = url.slice(url.indexOf("?") + 1);
  if (query === "") {
    return refuse("missing query");
  }
  const seenNames = [];
  for (const segment of query.split("&")) {
    if (segment === "") {
      return refuse("empty query parameter");
    }
    const equals = segment.indexOf("=");
    if (equals === -1) {
      return refuse(`query parameter \`${decodeURIComponent(segment)}\` is missing its value`);
    }
    const name = decodeURIComponent(segment.slice(0, equals));
    if (!["camera", "cameras", "start", "end"].includes(name)) {
      return refuse(`unknown query parameter \`${name}\``);
    }
    if (seenNames.includes(name)) {
      return refuse(`repeated query parameter \`${name}\``);
    }
    seenNames.push(name);
  }
  if (seenNames.includes("camera") && seenNames.includes("cameras")) {
    return refuse("`camera` and `cameras` are alternatives");
  }
  for (const required of ["start", "end"]) {
    if (!seenNames.includes(required)) {
      return refuse(`missing required query parameter \`${required}\``);
    }
  }
  return false;
};

module.exports = { refuseMalformedRecordingsQuery };
