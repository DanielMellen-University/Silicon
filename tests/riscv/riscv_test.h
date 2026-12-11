#ifndef SILICON_RISCV_TEST_H
#define SILICON_RISCV_TEST_H

/* Platform glue only: leave the upstream instruction assertions unchanged. */
#define TESTNUM gp
#define RVTEST_RV64U
#define RVTEST_CODE_BEGIN .section .text.init,"ax"; .balign 4; .global _start; _start:
#define RVTEST_CODE_END
#define RVTEST_DATA_BEGIN .section .data,"aw"; .balign 16; .global begin_signature; begin_signature:
#define RVTEST_DATA_END .balign 16; .global end_signature; end_signature:

/* a7 identifies this environment; a0 is zero for pass or the failed case. */
#define RVTEST_PASS li a0, 0; li a7, 0x53494c49; ecall
#define RVTEST_FAIL mv a0, TESTNUM; bnez a0, 991f; li a0, -1; 991: li a7, 0x53494c49; ecall
#endif
