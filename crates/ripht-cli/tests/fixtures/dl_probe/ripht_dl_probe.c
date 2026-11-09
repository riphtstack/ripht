/* A shared extension for dl(): it calls an engine function nothing in ripht
 * calls, so it loads only when the binary exports the whole PHP API. */
#include "php.h"
#include "ext/random/php_random.h"

PHP_FUNCTION(ripht_dl_probe)
{
    ZEND_PARSE_PARAMETERS_NONE();
    double lcg = php_combined_lcg();
    RETURN_BOOL(lcg >= 0.0 && lcg < 1.0);
}

ZEND_BEGIN_ARG_WITH_RETURN_TYPE_INFO_EX(arginfo_ripht_dl_probe, 0, 0, _IS_BOOL, 0)
ZEND_END_ARG_INFO()

static const zend_function_entry ripht_dl_probe_functions[] = {
    PHP_FE(ripht_dl_probe, arginfo_ripht_dl_probe)
    PHP_FE_END
};

zend_module_entry ripht_dl_probe_module_entry = {
    STANDARD_MODULE_HEADER,
    "ripht_dl_probe",
    ripht_dl_probe_functions,
    NULL,
    NULL,
    NULL,
    NULL,
    NULL,
    "1.0",
    STANDARD_MODULE_PROPERTIES
};

ZEND_GET_MODULE(ripht_dl_probe)
