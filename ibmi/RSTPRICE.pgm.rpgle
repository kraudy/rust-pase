**FREE
ctl-opt dftactgrp(*no) actgrp(*new);

dcl-pi *n;
  p_code   char(20);
  p_qty    int(10);
  p_price  packed(9:2);
  p_total  packed(11:2);
  p_status varchar(40);
end-pi;

dcl-s subtotal packed(11:2);

if p_qty <= 0 or p_price < 0;
  p_total = 0;
  p_status = 'ERR: INVALID QTY OR PRICE';
  *inlr = *on;
  return;
endif;

subtotal = p_qty * p_price;

if p_qty >= 10;
  subtotal = %dech(subtotal * 0.90 : 11 : 2);
  p_total = %dech(subtotal * 1.15 : 11 : 2);
  p_status = 'OK:' + %trim(p_code) + ' BULK10+IVA15';
else;
  p_total = %dech(subtotal * 1.15 : 11 : 2);
  p_status = 'OK:' + %trim(p_code) + ' STD+IVA15';
endif;

*inlr = *on;
return;
