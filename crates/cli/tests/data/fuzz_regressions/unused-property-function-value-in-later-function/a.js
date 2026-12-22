var handler = {};
function setUp() {
  use(handler);
  handler.retryLimit = 3;
}
use(setUp);
app.reset = function(a) {
  handler = class {};
};
