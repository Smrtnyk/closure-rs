var counter = {};
app.reset = function(a) {
  counter = function(b) {
    counter.lastArg = a;
    a = b;
  };
};
(function() {
  use(new counter());
  counter.runTotal = 2;
  use(counter.stepWidth);
})();
