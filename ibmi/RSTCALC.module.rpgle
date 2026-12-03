**FREE
ctl-opt nomain;

dcl-proc calc_net_cents export;
  dcl-pi *n int(10);
    p_qty   int(10) value;
    p_cents int(10) value;
  end-pi;

  dcl-s subtotal packed(15:2);
  dcl-s total    packed(15:2);
  dcl-s cents    packed(15:0);

  if p_qty <= 0 or p_cents < 0;
    return -1;
  endif;

  subtotal = p_qty * (p_cents / 100);
  if p_qty >= 10;
    subtotal = %dech(subtotal * 0.90 : 15 : 2);
  endif;
  total = %dech(subtotal * 1.15 : 15 : 2);
  cents = %dech(total * 100 : 15 : 0);

  if cents > 2147483647;
    return -1;
  endif;
  return %int(cents);
end-proc;

dcl-proc quote_item export;
  dcl-pi *n int(10);
    p_code   char(20) const;
    p_qty    int(10) const;
    p_price  packed(9:2) const;
    p_total  packed(11:2);
    p_status varchar(40);
  end-pi;

  dcl-s subtotal packed(11:2);

  if p_qty <= 0 or p_price < 0;
    p_total = 0;
    p_status = 'ERR: INVALID QTY OR PRICE';
    return -1;
  endif;

  subtotal = p_qty * p_price;
  if p_qty >= 10;
    subtotal = %dech(subtotal * 0.90 : 11 : 2);
    p_total = %dech(subtotal * 1.15 : 11 : 2);
    p_status = 'SRVPGM:' + %trim(p_code) + ' BULK10+IVA15';
  else;
    p_total = %dech(subtotal * 1.15 : 11 : 2);
    p_status = 'SRVPGM:' + %trim(p_code) + ' STD+IVA15';
  endif;

  return 0;
end-proc;
