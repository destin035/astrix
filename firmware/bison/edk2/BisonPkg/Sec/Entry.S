#include <Base.h>
#include <Bison.h>

.text
  .balign 4
  .globl _ModuleEntryPoint
  .type _ModuleEntryPoint, @function
_ModuleEntryPoint:
  li sp, (HOST_STACK + HOST_STACK_SIZE)
  tail BisonSec
