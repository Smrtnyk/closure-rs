/** @constructor */ function A() {}
/** @type {number} @lends {A.prototype} */ var q1 = 1;
/** @type {number} @lends {A.prototype @const */ var q2 = 1;
/** @type {number} @lends A.prototype */ var q3 = 1;
/** @type {number}
 *  @lends {A.prototype
 *      } */ var q4 = 1;
/** @type {number}
 *  @lends {
 *    A.
 *    prototype
 *  }
 */ var q5 = 1;
/** @lends {A.prototype} @type {number} */ var q6 = 1;
var q7 = /** @constructor @lends {A.prototype} */ ({a: 1});
var q8 = /** @lends {A.prototype}
 @lends {A} text */ ({a: 1});
/** @lends {A} */ var q9 = {b: 1};
