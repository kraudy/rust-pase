**FREE
ctl-opt dftactgrp(*no) actgrp(*new);

dcl-pi *n;
  p_char   char(20);
  p_vchar  varchar(80);
  p_int    int(10);
  p_packed packed(9:2);
end-pi;

dcl-s trimmed varchar(20);

trimmed = %trim(p_char);
p_char = 'ILE:' + trimmed;
p_vchar = %trimr(p_vchar) + ' [OK]';
p_int = p_int * 2 + 1;
p_packed = p_packed + 1.25;

*inlr = *on;
return;
