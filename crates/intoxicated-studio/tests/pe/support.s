# What the MSVC startup library would provide: the vtable symbol type_info
# objects point to, and the thread-local storage directory.
	.section .rdata,"dr"
	.globl "??_7type_info@@6B@"
	.p2align 3
"??_7type_info@@6B@":
	.quad 0
	.globl _tls_index
	.data
	.p2align 2
_tls_index:
	.long 0
	.globl _fltused
_fltused:
	.long 0
	.section .tls,"dw"
	.globl _tls_start
	.p2align 4
_tls_start:
	.quad 0
	.section .tls$ZZZ,"dw"
	.globl _tls_end
_tls_end:
	.quad 0
	.section .rdata$T,"dr"
	.globl _tls_used
	.p2align 3
_tls_used:
	.quad _tls_start
	.quad _tls_end
	.quad _tls_index
	.quad 0
	.long 0
	.long 0x00500000

# __chkstk: rax = frame size, preserved along with every other register.
# Touches each page between the current stack limit (gs:0x10) and the new
# frame, as Microsoft's does.
	.text
	.globl __chkstk
	.p2align 4
__chkstk:
	pushq %r10
	pushq %r11
	leaq 24(%rsp), %r10
	subq %rax, %r10
	movq %gs:0x10, %r11
	andq $-4096, %r10
1:	cmpq %r11, %r10
	jae 2f
	leaq -4096(%r11), %r11
	movb $0, (%r11)
	jmp 1b
2:	popq %r11
	popq %r10
	ret
