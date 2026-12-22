var own = {};
/** @nosideeffects */ own.assigned = function() {};
own.onFunction = /** @nosideeffects */ function() {};
/** @nosideeffects */ own.outerWins = /** @return {number} */ function() {};
/** @nosideeffects */ own.named = function inner() {};
/** @nosideeffects */ function declared() {}
/** @nosideeffects */ var variable = function() {};
/** @nosideeffects */ var conditional = 1 ? function() {} : function() {};
/** @nosideeffects */ own.lit = {member: function() {}};
own.plain = function() {};
own.alias = Math.sin;
