/* jcode es glibc; gcompat (Alpine) no trae estos dos símbolos. */
int mallopt(int param, int value) { return 1; }
int __res_init(void) { return 0; }
