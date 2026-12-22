window.laneIso = function(a) {
  return Date.prototype.toISOString ? a : function(d) { return 'b' + d; };
};
window.laneFind = function(a) {
  if (!Array.prototype.find) {
    a = null;
  }
  return Array.prototype.find;
};
window.laneThen = function(a) {
  var old = Promise.prototype.then;
  if (old != a && Promise.prototype.then instanceof Function) return Promise.prototype.then;
  /** @type {number} */ var n = Promise.prototype.then;
  return typeof document.title == 'string' && document.title - n;
};
