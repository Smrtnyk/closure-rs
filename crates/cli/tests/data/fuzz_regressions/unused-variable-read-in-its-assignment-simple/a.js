window['init'] = function(y) {
  function debug() { return false; }
  var cache = {};
  window['get'] = function(x) { if (debug()) alert(cache); cache = cache || x; alert(debug()); };
};
